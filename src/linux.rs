// linux.rs — รันไฟล์โปรแกรมของ Linux (x86-64) บน OS ของเรา โดยไม่ต้องแก้โปรแกรม
//
// แนวคิด OS:
// - ไฟล์โปรแกรมของ Linux กับของเราเป็น ELF เหมือนกัน และ CPU ก็ตัวเดียวกัน สิ่งที่ต่างคือ "ภาษาที่คุยกับเคอร์เนล"
//   (ABI): Linux ใช้คำสั่ง syscall + ตารางหมายเลขของมันเอง (เช่น 1 = write, 9 = mmap)
//   ไฟล์นี้คือล่าม: รับเลขของ Linux แล้วทำงานด้วยระบบไฟล์/หน่วยความจำ/เวลาของเรา (แนวเดียวกับ WSL รุ่นแรก)
// - โปรแกรมต้องเป็นแบบ PIE (วางที่อยู่ไหนก็ได้) เพราะ 4 GiB แรกเป็นของเคอร์เนลเรา
//   โปรแกรมแบบ dynamic บอกชื่อ "interpreter" (ตัวโหลดไลบรารี เช่น /lib/ld-musl-x86_64.so.1) เราโหลดให้ทั้งคู่
//   แล้วเริ่มที่ interpreter มันไปโหลดไลบรารีที่เหลือเองผ่าน open + mmap
// - ตอนเริ่ม เคอร์เนลวางของบน stack ให้: argc, argv, ตัวแปรแวดล้อม และ "auxv" (ข้อมูลที่ libc ต้องรู้ เช่นขนาดหน้า)
// - เลขที่ยังไม่รู้จัก คืน -ENOSYS (libc ส่วนใหญ่มีทางสำรอง) และจดลง serial ไว้ให้เรามาเติม
//
// - โปรแกรมเปิดโปรแกรมอื่นแบบ Unix: fork = สำเนาตัวเองทั้งตัว, exec = เปลี่ยนตัวเองเป็นโปรแกรมใหม่, wait = รอลูกจบ
//   shell ทำ "ls | grep x" ด้วยการ fork สองครั้ง ต่อท่อให้ แล้วลูกแต่ละตัว exec โปรแกรมของมัน
// - signal = เคอร์เนลสะกิดโปรแกรม (Ctrl+C = SIGINT, ลูกจบ = SIGCHLD) โปรแกรมเลือกได้ว่าจะจบ ไม่สนใจ หรือเรียกฟังก์ชันของมัน
//   เราส่งให้ตอนโปรแกรมกำลังจะกลับจาก system call โดยแก้รีจิสเตอร์ให้ไปโผล่ที่ฟังก์ชันนั้นแทน
//
// - thread = โปรแกรมเดียวทำหลายอย่างพร้อมกันบนหลายคอร์ ใช้หน่วยความจำและ fd ร่วมกัน แต่มีรีจิสเตอร์, stack
//   และชุด signal ที่ขอพักไว้เป็นของตัวเอง (State = ของทั้งโปรแกรม, Thread = ของแต่ละตัว)
// - socket อยู่ใน linux_socket.rs
//
// ยังไม่มี: หน่วยความจำร่วมข้ามโปรแกรม, หยุดงานชั่วคราว (Ctrl+Z)

use crate::fs::{self, FsError, FIFO_FILE, FS, SOCKET_FILE};
use crate::pic::{ticks, TIMER_HZ};
use crate::process::{self, errno};
use crate::vm::{self, in_user, AddressSpace, Kind, Region, SharedMemory, Space, EXEC, READ, USER_BASE, USER_END, WRITE};
use crate::spin::SpinLock;
use crate::tasks::{self, Context, Exit};
use alloc::format;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

const EPERM: i64 = 1;
const EACCES: i64 = 13;
const ENOENT: i64 = 2;
const EINTR: i64 = 4;
const EBADF: i64 = 9;
const E2BIG: i64 = 7;
const ENOEXEC: i64 = 8;
const ECHILD: i64 = 10;
const EAGAIN: i64 = 11;
const ESRCH: i64 = 3;
const ENOMEM: i64 = 12;
const EFAULT: i64 = 14;
const EEXIST: i64 = 17;
const ENODEV: i64 = 19;
const ENOTDIR: i64 = 20;
const EISDIR: i64 = 21;
const EINVAL: i64 = 22;
const EMFILE: i64 = 24;
const ENOTTY: i64 = 25;
const EFBIG: i64 = 27;
const ESPIPE: i64 = 29;
const EPIPE: i64 = 32;
const ERANGE: i64 = 34;
const ENOSYS: i64 = 38;
const ETIMEDOUT: i64 = 110;

const ENXIO: i64 = 6;
const ENOTSUP: i64 = 95;

#[path = "linux_socket.rs"]
mod socket;
#[path = "linux_unix.rs"]
mod unix;
#[path = "linux_wayland.rs"]
mod wayland;
#[path = "linux_more.rs"]
mod more;
#[path = "linux_proc.rs"]
mod proc;
use proc::Node;
#[path = "linux_pty.rs"]
mod pty;
#[path = "linux_cage.rs"]
mod cage;
#[path = "linux_sound.rs"]
mod sound;

const PAGE: u64 = 4096;
const MOST_STACK: u64 = 8 << 20; // stack โตเองได้ถึงเท่านี้ (เท่า Linux)

// โปรแกรมวางตรงไหน: สุ่มใหม่ทุกครั้งที่เปิด (ASLR) คนที่เจาะโปรแกรมได้จะเดาไม่ถูกว่าอะไรอยู่ตรงไหน
fn somewhere(base: u64, pages: u64) -> u64 {
    let mut dice = [0u8; 8];
    crate::random::fill(&mut dice);
    base + u64::from_le_bytes(dice) % pages * PAGE
}
const MAX_FDS: usize = 4096;

// ช่วงหน่วยความจำของโปรแกรมไว้อ่าน None = มีส่วนที่ใช้ไม่ได้ (ตอบ EFAULT)
fn user_slice(address: u64, length: u64) -> Option<vm::UserBytes> {
    if length == 0 {
        return Some(vm::UserBytes::empty());
    }
    if vm::fault_in(address, length, false).is_ok() { process::user_slice(address, length) } else { None }
}

// ช่วงที่เคอร์เนลจะเขียน: โปรแกรมต้องเขียนเองได้ด้วย
fn user_room(address: u64, length: u64) -> Option<vm::UserBytes> {
    if length == 0 {
        return Some(vm::UserBytes::empty());
    }
    if vm::fault_in(address, length, true).is_ok() { process::user_slice(address, length) } else { None }
}

fn page_up(x: u64) -> u64 {
    x.saturating_add(PAGE - 1) & !(PAGE - 1)
}

// ---------- ข้อมูลของโปรแกรม ----------

// อ่านรายชื่อถึงไหนแล้ว ถ่ายรายชื่อไว้ตอนเริ่มอ่าน: โปรแกรมลบไฟล์ระหว่างอ่าน (rm -r) ลำดับจะไม่เลื่อน และไม่ต้องสร้างใหม่ทุกครั้ง
#[derive(Default)]
struct Listing {
    at: usize,
    names: Vec<(String, u8, u64)>, // ชื่อ, ชนิด, inode
}

struct File {
    path: String,
    handle: Arc<fs::Handle>, // เนื้อไฟล์อยู่ใน fs.rs ทุกโปรแกรมที่เปิดไฟล์นี้ใช้ชุดเดียวกัน
    pos: usize,
    readable: bool,
    writable: bool,
    append: bool,
    seals: Option<Arc<AtomicU32>>, // memfd: สัญญาอะไรไว้แล้วบ้าง (more.rs) None = ไฟล์ทั่วไป ผนึกไม่ได้
}

// ท่อ: ปลายเขียนกับปลายอ่านถูกนับแยกกัน ปลายไหนเหลือ 0 fd = ฝั่งนั้นปิดแล้ว
#[derive(Default)]
struct Pipe {
    data: SpinLock<alloc::collections::VecDeque<u8>>,
    readers: AtomicU32,
    writers: AtomicU32,
    opened: [AtomicU32; 2], // ท่อมีชื่อ (FIFO): เคยมีคนเปิดฝั่งอ่าน/ฝั่งเขียนกี่ครั้ง
    arrived: AtomicU32,     // มีของเข้ามากี่ครั้ง / เขียนแล้วเต็มกี่ครั้ง (epoll แบบ edge)
    full: AtomicU32,
    crowded: AtomicBool, // มีคนเขียนไม่ได้เพราะเต็ม: คนอ่านต้องสั่นกระดิ่งบอกเมื่อมีที่ว่าง
}

impl Pipe {
    fn came(&self) -> tasks::Bells {
        tasks::bell(self, 0)
    }

    fn room(&self) -> tasks::Bells {
        tasks::bell(self, 1)
    }

    // เพิ่งเอาของออกไป
    fn drained(&self) {
        if self.crowded.swap(false, Ordering::SeqCst) {
            tasks::ring(self.room());
        }
    }
}

#[derive(Clone)]
enum Object {
    Terminal(u32), // หน้าต่าง Terminal ของเรา (เลขเดียวกับ State.terminal) = /dev/tty1, tty2, ...
    File(Arc<SpinLock<File>>), // Arc: dup() ได้ fd ใหม่ที่ใช้ตำแหน่งอ่านร่วมกัน
    Folder { path: String, at: Arc<SpinLock<Listing>> },
    Null,
    Sound(Arc<sound::Pcm>), // /dev/snd/pcmC0D0p
    SoundCard,              // /dev/snd/controlC0
    Map(u8), // /proc/self/uid_map, gid_map, setgroups ที่เปิดไว้เขียน (cage::write_map)
    Zero,
    Random,
    Full, // /dev/full: เขียนแล้ว "ดิสก์เต็ม" เสมอ
    PipeRead(Arc<Pipe>),
    PipeWrite(Arc<Pipe>),
    PipeBoth(Arc<Pipe>), // ท่อมีชื่อที่เปิดทั้งอ่านและเขียน
    Unix(Arc<unix::Local>),
    Socket(Arc<socket::Socket>),
    Event(Arc<SpinLock<(u64, bool, u32)>>), // eventfd: ค่า, ลดทีละหนึ่ง, เคยถูกเพิ่มกี่ครั้ง
    Timer(Arc<SpinLock<more::Timer>>),
    Signals(Arc<core::sync::atomic::AtomicU64>), // signalfd: ชุด signal ที่รับ
    Process(u32),                                // pidfd
    Pty(Arc<pty::Pty>, bool),                    // เทอร์มินัลเสมือน (true = ปลาย master)
    Epoll(Arc<SpinLock<Vec<socket::Watch>>>),
}

#[derive(Clone, Copy, Default)]
struct Action {
    handler: u64, // 0 = ตามปกติ, 1 = ไม่สนใจ, อื่น ๆ = ฟังก์ชันของโปรแกรม
    flags: u64,
    restorer: u64,
    mask: u64,
}

// ของที่ fd ถืออยู่ สร้าง/ก๊อป = นับเพิ่ม หมดอายุ (Drop) = นับลด จึงนับถูกเองไม่ว่า fd จะอยู่ในตารางของโปรแกรม
// ถูก fork ก๊อปไป หรือกำลังเดินทางไปหาอีกโปรแกรมในกล่องของ unix socket
struct Held(Object);

impl Object {
    fn count(&self, change: i32) {
        let add = |n: &AtomicU32| {
            n.fetch_add(change as u32, Ordering::SeqCst); // + (-1 แบบไม่มีเครื่องหมาย) = ลบหนึ่ง
        };
        match self {
            Object::PipeRead(p) => add(&p.readers),
            Object::PipeWrite(p) => add(&p.writers),
            Object::PipeBoth(p) => {
                add(&p.readers);
                add(&p.writers);
            }
            Object::Unix(s) => add(&s.opens),
            Object::Socket(s) => add(&s.opens),
            Object::Pty(p, master) => add(if *master { &p.masters } else { &p.slaves }),
            _ => {}
        }
    }
}

impl Held {
    fn new(object: Object) -> Held {
        object.count(1);
        Held(object)
    }
}

impl Clone for Held {
    fn clone(&self) -> Held {
        Held::new(self.0.clone())
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.0.count(-1);
    }
}

#[derive(Clone)]
struct Fd {
    object: Held,
    cloexec: bool,
    flags: Arc<AtomicU32>, // ของการเปิดครั้งนั้น: dup, fork และคนที่ได้รับ fd ไป ใช้ร่วมกัน (O_NONBLOCK, O_APPEND)
}

impl Fd {
    fn new(object: Object, flags: u64) -> Fd {
        Fd { object: Held::new(object), cloexec: flags & 0x80000 != 0, flags: Arc::new(AtomicU32::new(flags as u32 & !0x80000)) }
    }
}

// ใครส่ง signal มา และเพราะอะไร (siginfo ของ Linux)
#[derive(Clone, Copy, Default)]
struct Sender {
    code: i32, // 0 = kill, -6 = tkill, 0x80 = เคอร์เนล, 1/2 = ลูกจบเอง/ถูก signal
    pid: u32,
    uid: u32,
    status: i32,
}

impl Sender {
    const KERNEL: Sender = Sender { code: 0x80, pid: 0, uid: 0, status: 0 };

    // siginfo_t 128 ไบต์
    fn info(&self, signal: u32) -> [u8; 128] {
        let mut b = [0u8; 128];
        for (at, v) in [(0, signal), (8, self.code as u32), (16, self.pid), (20, self.uid), (24, self.status as u32)] {
            b[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
}

#[derive(Clone, Default)]
struct Thread {
    id: u32,
    blocked: u64, // signal ที่ขอพักไว้ก่อน (บิตที่ n-1)
    pending: u64, // signal ที่เจาะจงส่งถึง thread นี้
    before_suspend: Option<u64>,
    alt: (u64, u64),  // stack สำรองสำหรับรับ signal (sigaltstack): ที่อยู่, ขนาด
    fault: u64,       // ที่อยู่ที่ทำให้เกิด SIGSEGV ล่าสุด
    filter: Option<Arc<cage::Filter>>, // seccomp: ถามตัวกรองนี้ก่อนทำทุก system call
    trap: Option<(u32, u32, u64)>,     // ตัวกรองส่งเรื่องให้โปรแกรมตัดสิน (SIGSYS): ค่าที่แนบ, เลขคำสั่ง, ที่อยู่
}

// นาฬิกาปลุกที่ใกล้ที่สุดของทุกโปรแกรม (tick) desktop ดูตัวเลขนี้ทุกรอบโดยไม่ต้องถือกุญแจ
static NEXT_ALARM: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(u64::MAX);

#[derive(Clone)]
struct State {
    pid: u32,
    threads: Vec<Thread>, // ที่ยังไม่จบ
    parent: u32,
    group: u32,    // กลุ่มงาน: ทุกโปรแกรมใน "a | b | c" อยู่กลุ่มเดียวกัน Ctrl+C ส่งให้ทั้งกลุ่ม
    terminal: u32, // = pid ของโปรแกรมแรกที่ terminal ของเราเปิด
    session: u32,  // กลุ่มของกลุ่มงาน (setsid): หนึ่ง session ใช้เทอร์มินัลเดียวกัน
    pty: Option<Arc<pty::Pty>>, // เทอร์มินัลประจำที่ไม่ใช่หน้าต่างของเรา
    cwd: String,    // path ทั้งหมดในนี้เป็นแบบภายใน: นับจากรากจริง ไม่มี / นำหน้า
    root: Arc<str>, // รากที่โปรแกรมเห็น ("" = รากจริง, "debian" = อยู่ในห้องนั้น ออกไม่ได้, cage::VOID = ไม่มีอะไรเลย)
    fs: u32,        // โปรแกรมที่เลขนี้เท่ากันใช้ราก/โฟลเดอร์ปัจจุบัน/umask ชุดเดียวกัน (CLONE_FS)
    cage: cage::Cage,
    ids: Ids,
    line: Arc<[u8]>, // argv คั่นด้วย \0 (/proc/PID/cmdline)
    exe: String,
    brk_start: u64,
    brk: u64,
    fds: Vec<Option<Fd>>,
    umask: u16,
    actions: Vec<Action>, // ช่อง 1-64
    pending: u64,         // signal ที่มาถึงโปรแกรมแล้วยังไม่ได้ส่ง (thread ไหนรับก็ได้)
    killed: Option<u32>,  // ถูก signal ไหนสั่งจบจากข้างนอก
    alarm: (u64, u64),    // SIGALRM ครั้งต่อไปเมื่อไร (0 = ไม่ได้ตั้ง), ซ้ำทุกกี่ tick
    senders: Vec<Sender>, // ช่อง 1-64: signal นั้นครั้งล่าสุดมาจากใคร
    limits: [(u64, u64); 16], // เพดานของโปรแกรม (ปัจจุบัน, สูงสุดที่ตั้งได้)
    borrowed: bool,       // vfork: กำลังใช้หน่วยความจำของแม่อยู่ แม่รอจนเรา exec หรือจบ
    children_time: u64,   // เวลา CPU ของลูกที่จบและถูก wait แล้ว (นาโนวินาที)
    time: u64,            // เวลา CPU ของเราเอง จดตอนจบ
    death_signal: u32,    // แม่จบแล้วส่ง signal นี้ให้เรา (prctl PR_SET_PDEATHSIG)
    ended: Option<u32>,   // จบแล้ว: สถานะแบบที่ wait4 คืน (ตัวเองเป็น "zombie" รอแม่มาอ่าน)
}

// ตัวตนสามชุดของ Unix: ตัวจริง, ที่มีผลตอนนี้ (เคอร์เนลใช้ตัดสินสิทธิ์), ที่เก็บไว้สลับกลับ
// โปรแกรมที่เริ่มเป็น root ลดตัวเองเป็นคนอื่นก่อนแตะของที่ไม่ไว้ใจ (apt โหลดไฟล์ในนาม _apt)
#[derive(Clone, Copy)]
struct Ids {
    user: [u32; 3],
    group: [u32; 3],
}

impl Ids {
    fn of(uid: u32, gid: u32) -> Ids {
        Ids { user: [uid; 3], group: [gid; 3] }
    }
}

// ค่าที่ผูกกับหน้าต่าง terminal ไม่ใช่กับโปรแกรม: vi เปลี่ยนโหมดแล้ว shell ที่เป็นแม่ก็เห็น
struct Terminal {
    id: u32,
    number: u32, // /dev/tty เบอร์นี้
    foreground: u32,   // กลุ่มงานที่ได้รับ Ctrl+C
    settings: [u8; 36], // struct termios
}

const LFLAG: usize = 12; // ตำแหน่งของ c_lflag: บิต 0 = Ctrl+C เป็น signal, บิต 1 = รับทีละบรรทัด, บิต 3 = ขึ้นจอให้

static STATES: SpinLock<Vec<State>> = SpinLock::new(Vec::new());
static TERMINALS: SpinLock<Vec<Terminal>> = SpinLock::new(Vec::new());

fn default_settings() -> [u8; 36] {
    let mut t = [0u8; 36];
    for (i, v) in [0x500u32, 0x5, 0xBF, 0x8A3B].into_iter().enumerate() {
        t[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    // แป้นควบคุม: Ctrl+C, Ctrl+\, Backspace, Ctrl+U, Ctrl+D, VTIME, VMIN
    t[17..24].copy_from_slice(&[3, 0x1C, 0x7F, 0x15, 4, 0, 1]);
    t
}

fn state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let pid = tasks::current_process();
    let mut all = STATES.lock();
    match all.iter().position(|s| s.pid == pid) {
        Some(i) => f(&mut all[i]),
        None => {
            // หน้าต่าง terminal ปิดไปแล้วและข้อมูลของเราถูกล้าง: จบตามไป
            drop(all);
            stopped()
        }
    }
}

// ข้อมูลของ thread ที่กำลังทำ
fn thread<R>(f: impl FnOnce(&mut Thread) -> R) -> R {
    let id = tasks::current_id();
    state(|s| {
        let i = s.threads.iter().position(|t| t.id == id).unwrap_or_else(|| {
            s.threads.push(Thread { id, ..Thread::default() });
            s.threads.len() - 1
        });
        f(&mut s.threads[i])
    })
}

// signal ที่ส่งให้ thread นี้ได้ตอนนี้
fn deliverable() -> u64 {
    let (blocked, own) = thread(|t| (t.blocked, t.pending));
    (own | state(|s| s.pending)) & !blocked
}

// None = หน้าต่างนั้นปิดไปแล้ว
fn terminal<R>(id: u32, f: impl FnOnce(&mut Terminal) -> R) -> Option<R> {
    TERMINALS.lock().iter_mut().find(|t| t.id == id).map(f)
}

fn line_flags(id: u32) -> u32 {
    terminal(id, |t| u32_at(&t.settings, LFLAG).unwrap_or(0)).unwrap_or(0)
}

// รอจนมีเหตุการณ์ใหม่ (seen = เลขที่จดไว้ก่อนเช็กเงื่อนไข) มี signal มา = เลิกรอ
fn wait(seen: u64, until: u64) -> Result<(), i64> {
    wait_on(seen, until, tasks::RARE)
}

fn wait_on(seen: u64, until: u64, bells: tasks::Bells) -> Result<(), i64> {
    if tasks::should_stop() {
        // คืนไปตามทางปกติให้ทุกอย่างที่ถืออยู่ถูกปล่อย (จบตรงนี้เลย = Arc ค้าง socket ไม่ถูกปิด) แล้ว system_call จบให้
        return Err(-EINTR);
    }
    if deliverable() != 0 {
        return Err(-EINTR);
    }
    tasks::wait_on(seen, until, bells);
    Ok(())
}

fn object(fd: u64) -> Option<Object> {
    state(|s| s.fds.get(fd as usize).and_then(|f| f.as_ref()).map(|f| f.object.0.clone()))
}

fn add_fd(object: Object, flags: u64, lowest: usize) -> i64 {
    install(Fd::new(object, flags), lowest)
}

// ใส่ fd ลงช่องว่างช่องแรก คืนเลขช่อง
fn install(fd: Fd, lowest: usize) -> i64 {
    state(|s| {
        let most = (s.limits[7].0 as usize).min(MAX_FDS);
        for i in lowest..most {
            if i >= s.fds.len() {
                s.fds.resize_with(i + 1, || None);
            }
            if s.fds[i].is_none() {
                s.fds[i] = Some(fd);
                return i as i64;
            }
        }
        -EMFILE
    })
}

// ---------- ล็อกไฟล์ (fcntl และ flock) ----------
// โปรแกรมที่ใช้ไฟล์เดียวกัน (เช่น SQLite) ตกลงกันว่าใครอ่าน/เขียนช่วงไหนได้ เคอร์เนลแค่จดว่าใครถืออะไร ไม่ได้ห้าม read/write

#[derive(Clone, Copy, PartialEq)]
enum Owner {
    Program(u32), // fcntl: เป็นของทั้งโปรแกรม ปิด fd ไหนของไฟล์นี้ก็ตาม = หลุดหมด (กติกาแปลก ๆ ของ POSIX)
    Opened(usize), // flock และ fcntl แบบ OFD: เป็นของการเปิดครั้งนั้น (ที่อยู่ของ File) ลูกที่ fork ใช้ร่วมกัน
}

#[derive(Clone, Copy)]
struct Lock {
    file: u64,
    owner: Owner,
    whole: bool, // flock: คนละชุดกับ fcntl ไม่ขวางกัน
    start: u64,
    end: u64, // ไม่รวม
    write: bool,
}

static LOCKS: SpinLock<Vec<Lock>> = SpinLock::new(Vec::new());

impl Lock {
    // ล็อกของคนอื่นที่ขวางอันนี้
    fn blocker(&self, all: &[Lock]) -> Option<Lock> {
        all.iter().find(|l| l.file == self.file && l.whole == self.whole && l.owner != self.owner && l.start < self.end && self.start < l.end && (l.write || self.write)).copied()
    }

    // แทนที่ล็อกเดิมของเราในช่วงนี้ (hold = false: ปล่อย) ล็อกเดิมที่ยาวกว่าเหลือหัวกับท้ายไว้
    fn apply(&self, all: &mut Vec<Lock>, hold: bool) {
        let mut rest = Vec::new();
        all.retain(|l| {
            let ours = l.file == self.file && l.whole == self.whole && l.owner == self.owner && l.start < self.end && self.start < l.end;
            if ours && l.start < self.start {
                rest.push(Lock { end: self.start, ..*l });
            }
            if ours && l.end > self.end {
                rest.push(Lock { start: self.end, ..*l });
            }
            !ours
        });
        all.append(&mut rest);
        if hold {
            all.push(*self);
        }
    }

    // รอจนได้ (wait_for = false: ไม่ได้ตอบ EAGAIN ทันที)
    fn take(&self, wait_for: bool) -> i64 {
        loop {
            let seen = tasks::event_count();
            {
                let mut all = LOCKS.lock();
                if self.blocker(&all).is_none() {
                    self.apply(&mut all, true);
                    break;
                }
            }
            if !wait_for {
                return -EAGAIN;
            }
            if let Err(e) = wait(seen, u64::MAX) {
                return e;
            }
        }
        tasks::notify_event(); // เปลี่ยนจากเขียนเป็นอ่าน: คนอื่นอาจเข้าได้แล้ว
        0
    }
}

// ปล่อยล็อกที่ตรงเงื่อนไข แล้วปลุกคนที่รอ
fn unlock(which: impl Fn(&Lock) -> bool) {
    let mut all = LOCKS.lock();
    let before = all.len();
    all.retain(|l| !which(l));
    let changed = all.len() != before;
    drop(all);
    if changed {
        tasks::notify_event();
    }
}

// โปรแกรมปิด fd นี้เอง
fn unlock_closed(object: &Object) {
    if let Object::File(file) = object {
        let (number, me) = (file.lock().handle.number(), Owner::Program(tasks::current_process()));
        unlock(|l| l.file == number && l.owner == me);
    }
}

impl File {
    fn sealed(&self) -> Option<u32> {
        self.seals.as_ref().map(|s| s.load(Ordering::SeqCst))
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let me = Owner::Opened(self as *const File as usize);
        LOCKS.lock().retain(|l| l.owner != me); // คนที่รออยู่ตื่นมาดูเองทุก 50 ms
    }
}

// fcntl 5 F_GETLK, 6 F_SETLK, 7 F_SETLKW และ 36-38 แบบ OFD  struct flock: ชนิด, นับจากไหน, เริ่ม, ยาว, pid
fn record_lock(file: &Arc<SpinLock<File>>, command: u64, address: u64) -> i64 {
    let Some(raw) = user_slice(address, 32).map(|b| b.to_vec()) else { return -EFAULT };
    let (kind, whence) = (u16::from_le_bytes([raw[0], raw[1]]), u16::from_le_bytes([raw[2], raw[3]]));
    let (offset, length) = (u64_at(&raw, 8).unwrap_or(0) as i64, u64_at(&raw, 16).unwrap_or(0) as i64);
    let (number, from, readable, writable, opened) = {
        let f = file.lock();
        let from = match whence { 0 => 0, 1 => f.pos as i64, 2 => f.handle.len() as i64, _ => return -EINVAL };
        (f.handle.number(), from, f.readable, f.writable, &*f as *const File as usize)
    };
    let Some(at) = from.checked_add(offset) else { return -EINVAL };
    let (start, end) = match length {
        0 => (at, i64::MAX),
        1.. => (at, at.saturating_add(length)),
        _ => (at.saturating_add(length), at),
    };
    if start < 0 || kind > 2 {
        return -EINVAL;
    }
    let owner = if command >= 36 { Owner::Opened(opened) } else { Owner::Program(tasks::current_process()) };
    let lock = Lock { file: number, owner, whole: false, start: start as u64, end: end as u64, write: kind == 1 };
    match command {
        5 | 36 => {
            let found = lock.blocker(&LOCKS.lock());
            let Some(l) = found else { return put(address, &2u16.to_le_bytes()) }; // F_UNLCK = ไม่มีใครขวาง
            let mut out = raw;
            out[0..2].copy_from_slice(&(l.write as u16).to_le_bytes());
            out[2..4].fill(0);
            out[8..16].copy_from_slice(&l.start.to_le_bytes());
            out[16..24].copy_from_slice(&(if l.end == i64::MAX as u64 { 0 } else { l.end - l.start }).to_le_bytes());
            out[24..28].copy_from_slice(&(if let Owner::Program(pid) = l.owner { pid } else { u32::MAX }).to_le_bytes());
            put(address, &out)
        }
        _ if kind == 2 => {
            lock.apply(&mut LOCKS.lock(), false);
            tasks::notify_event();
            0
        }
        _ if kind == 0 && !readable || kind == 1 && !writable => -EBADF,
        _ => lock.take(command == 7 || command == 38),
    }
}

// flock(fd, 1 อ่านร่วม | 2 คนเดียว | 8 ปล่อย, +4 = ไม่รอ)
fn flock(fd: u64, how: u64) -> i64 {
    match object(fd) {
        Some(Object::File(file)) => {
            let (number, opened) = { let f = file.lock(); (f.handle.number(), &*f as *const File as usize) };
            let lock = Lock { file: number, owner: Owner::Opened(opened), whole: true, start: 0, end: u64::MAX, write: how & 3 == 2 };
            match how & 11 {
                8 => {
                    lock.apply(&mut LOCKS.lock(), false);
                    tasks::notify_event();
                    0
                }
                1 | 2 => lock.take(how & 4 == 0),
                _ => -EINVAL,
            }
        }
        Some(_) => 0,
        None => -EBADF,
    }
}

fn flush(file: &SpinLock<File>) -> i64 {
    let handle = file.lock().handle.clone(); // ปล่อยกุญแจก่อนเขียนดิสก์
    simple(handle.flush())
}

// ปิด fd: คนสุดท้ายที่ใช้ไฟล์เป็นคนเขียนกลับ
fn close_fd(fd: Fd) -> i64 {
    let object = fd.object.0.clone();
    drop(fd); // นับออกก่อน แล้วค่อยดูว่ายังมีใครถืออยู่ไหม
    match object {
        // เขียนกลับทุกครั้งที่มีใครปิด: โปรแกรมอื่นอาจกำลังจะอ่านไฟล์นี้ต่อ (echo a > f; cat f)
        Object::File(file) => return flush(&file),
        // ไม่มี fd ไหนถือแล้ว = วางสาย/เลิกฟังเดี๋ยวนี้ ไม่รอ Arc (thread ที่ถูกหยุดกลางคันอาจยังถือค้างอยู่)
        Object::Socket(s) if s.opens.load(Ordering::SeqCst) == 0 => {
            s.close();
            crate::net::poll();
            tasks::ring(tasks::NET);
        }
        Object::PipeRead(p) | Object::PipeWrite(p) | Object::PipeBoth(p) => tasks::ring(tasks::both(p.came(), p.room())), // อีกฝั่งต้องรู้
        Object::Unix(s) => {
            if s.opens.load(Ordering::SeqCst) == 0 {
                s.close();
            }
            drop(s);
            unix::collect();
        }
        Object::Pty(p, _) => {
            p.closed();
            tasks::notify_event();
        }
        _ => {}
    }
    0
}

fn close_all(fds: Vec<Option<Fd>>) {
    if fds.is_empty() {
        return;
    }
    for fd in fds.into_iter().flatten() {
        close_fd(fd);
    }
}

// โปรแกรม pid จบแล้วด้วยสถานะนี้: บอกแม่ และจัดการลูกที่เหลือ
fn finish(pid: u32, status: u32) {
    unlock(|l| l.owner == Owner::Program(pid));
    let mut orphans = Vec::new();
    {
        let mut all = STATES.lock();
        let Some(i) = all.iter().position(|s| s.pid == pid) else { return };
        all[i].ended = Some(status);
        all[i].borrowed = false;
        all[i].time = tasks::cpu_time(pid);
        let parent = all[i].parent;
        let news = Sender { code: if status & 0x7F == 0 { 1 } else { 2 }, pid, uid: tasks::owner(pid).unwrap_or(0), status: if status & 0x7F == 0 { (status >> 8 & 0xFF) as i32 } else { (status & 0x7F) as i32 } };
        let keep = match all.iter_mut().find(|s| s.pid == parent && s.ended.is_none()) {
            Some(p) => {
                post(p, SIGCHLD, news);
                p.actions[SIGCHLD as usize].handler != 1 // แม่บอกว่าไม่สนใจลูก: ไม่ต้องเก็บสถานะไว้
            }
            None => false,
        };
        // เราเป็นหมายเลข 1 ของกรง: ทุกคนข้างในจบตาม
        if let Some(closing) = cage::closing(&all[i].cage, pid) {
            for s in all.iter_mut().filter(|s| s.pid != pid && s.ended.is_none() && closing.sees(&s.cage)) {
                post(s, SIGKILL, Sender::KERNEL);
                orphans.push(s.pid);
            }
        }
        // ลูกของเรา: ที่จบแล้วไม่มีใครมาอ่านสถานะอีก ที่ยังทำอยู่กลายเป็นไม่มีแม่ (ในกรง: ไปอยู่กับหมายเลข 1)
        let stays = |s: &State| !(s.parent == pid && s.ended.is_some()) && (keep || s.pid != pid);
        all.iter().filter(|s| !stays(s)).for_each(|s| cage::forget(&s.cage, s.pid));
        all.retain(stays);
        for s in all.iter_mut().filter(|s| s.parent == pid) {
            s.parent = Some(cage::step_parent(&s.cage)).filter(|&p| p != s.pid).unwrap_or(0);
            if s.death_signal != 0 && post(s, s.death_signal, Sender::KERNEL) {
                orphans.push(s.pid);
            }
        }
    }
    for pid in orphans {
        let _ = tasks::stop(pid);
    }
    tasks::notify_event();
}

// โปรแกรมที่ตายโดยไม่ได้บอกเรา (page fault, ถูกสั่งหยุด): เก็บกวาดแทน
fn sweep() {
    static SWEPT: AtomicU64 = AtomicU64::new(0);
    let ended = tasks::ended_count(); // อ่านก่อนดูรายชื่อ: จบเพิ่มระหว่างนั้นรอบหน้าดูใหม่
    if SWEPT.swap(ended, Ordering::SeqCst) == ended {
        return;
    }
    let mut gone = Vec::new();
    for s in STATES.lock().iter_mut().filter(|s| s.ended.is_none() && !tasks::alive(s.pid)) {
        gone.push((s.pid, s.killed.unwrap_or(SIGSEGV), core::mem::take(&mut s.fds)));
    }
    for (pid, status, fds) in gone {
        close_all(fds);
        finish(pid, status);
    }
}

// งาน keeper เรียกเป็นระยะ: โปรแกรมที่พังต้องวางสายที่ค้างอยู่ แม้ไม่มีใครเรียก system call
pub fn tidy() {
    sweep();
}

// จบโปรแกรมนี้ status แบบ wait4: รหัส << 8 หรือเลข signal
fn leave(status: u32) -> ! {
    let fds = state(|s| core::mem::take(&mut s.fds));
    close_all(fds);
    finish(tasks::current_process(), status);
    tasks::end_process(if status & 0x7F != 0 { 128 + (status & 0x7F) as i32 } else { (status >> 8 & 0xFF) as i32 })
}

// terminal เลิกใช้โปรแกรม pid แล้ว
// closing = ปิดหน้าต่าง: ทุกตัวที่มันเปิดไว้จบด้วย | จบเอง: ตัวที่ยังทำงานอยู่อยู่ต่อแบบ Linux
// ("brave-browser &" หรือตัวเปิดที่แตกลูกแล้วออก) สิ่งที่มันพิมพ์หลังจากนี้ทิ้งไป (write_bytes)
pub fn forget(pid: u32, closing: bool) {
    if !TERMINALS.lock().iter().any(|t| t.id == pid) {
        return;
    }
    // ที่แยก session ของตัวเองออกไปแล้ว (setsid: เซิร์ฟเวอร์ของ tmux, daemon) ตั้งใจอยู่ต่อโดยไม่มีเทอร์มินัล
    let mut gone = Vec::new();
    {
        let mut all = STATES.lock();
        let mut i = 0;
        while i < all.len() {
            if all[i].terminal == pid && (closing && all[i].session == pid || all[i].ended.is_some()) { gone.push(all.swap_remove(i)) } else { i += 1 }
        }
    }
    TERMINALS.lock().retain(|t| t.id != pid);
    for s in gone {
        let _ = tasks::stop(s.pid);
        close_all(s.fds);
    }
}

// ---------- signal ----------

const SIGINT: u32 = 2;
const SIGKILL: u32 = 9;
const SIGSEGV: u32 = 11;
const SIGBUS: u32 = 7;
const SIGSYS: u32 = 31;
const SIGCHLD: u32 = 17;

const fn bit(signal: u32) -> u64 {
    1 << (signal - 1)
}

// ไม่ทำอะไรโดยปกติ: ลูกจบ, เปลี่ยนขนาดจอ, ข้อมูลด่วน และกลุ่มหยุด/เดินต่อซึ่งเรายังไม่มี
fn harmless(signal: u32) -> bool {
    matches!(signal, 17..=23 | 28)
}

// จดว่ามี signal มาถึง (ยังไม่ส่ง) คืน true = ต้องสั่งหยุดจากข้างนอก เพราะมันอาจคำนวณอยู่ ไม่เรียก system call
fn post(s: &mut State, signal: u32, from: Sender) -> bool {
    let handler = s.actions[signal as usize].handler;
    // ที่ขอพักไว้ต้องจดเสมอ แม้ปกติไม่มีผล: โปรแกรมอาจรออ่านเอง (signalfd, sigwait) หรือตั้งฟังก์ชันรับทีหลัง
    let blocked = !s.threads.iter().any(|t| t.blocked & bit(signal) == 0);
    if signal != SIGKILL && !blocked && (handler == 1 || handler == 0 && harmless(signal)) {
        return false;
    }
    s.pending |= bit(signal);
    s.senders[signal as usize] = from;
    tasks::signal_arrived(s.pid);
    let fatal = signal == SIGKILL || handler == 0 && !blocked;
    if fatal {
        s.killed.get_or_insert(signal);
    }
    fatal
}

// target แบบของ kill(): >0 = โปรแกรมนั้น, 0 = กลุ่มของเรา, -1 = ทุกตัวใน terminal นี้, < -1 = กลุ่ม -target
fn kill(target: i32, signal: u32) -> i64 {
    if signal > 64 {
        return -EINVAL;
    }
    let me = tasks::current_process();
    let (group, terminal, cage) = state(|s| (s.group, s.terminal, s.cage.clone()));
    let uid = tasks::cred().uid;
    let mut found = false;
    let mut stop = Vec::new();
    for s in STATES.lock().iter_mut() {
        let hit = match target {
            1.. => s.pid == target as u32,
            0 => s.group == group,
            -1 => s.terminal == terminal && s.pid != me,
            _ => s.group == target.unsigned_abs(),
        } && cage.sees(&s.cage);
        if hit && s.ended.is_some() {
            found |= target > 0 && (uid == 0 || s.ids.user[0] == uid); // จบแล้วแต่แม่ยังไม่มารับผล: ยังนับว่ามีตัวตน
        } else if hit && (uid == 0 || tasks::owner(s.pid) == Some(uid)) {
            found = true;
            if signal > 0 && post(s, signal, Sender { code: 0, pid: me, uid, status: 0 }) && s.pid != me {
                stop.push(s.pid);
            }
        }
    }
    for pid in stop {
        let _ = tasks::stop(pid);
    }
    tasks::notify_event();
    if found { 0 } else { -ESRCH }
}

// ตั้งปลุก: ครบเวลาแล้วได้ SIGALRM คืนค่าเดิม (เหลืออีกกี่ tick, ซ้ำทุกกี่ tick)
fn set_alarm(new: Option<(u64, u64)>) -> (u64, u64) {
    let now = ticks();
    let old = state(|s| {
        let old = s.alarm;
        if let Some((after, every)) = new {
            s.alarm = (if after == 0 { 0 } else { now + after }, every);
        }
        old
    });
    if let Some((after @ 1.., _)) = new {
        NEXT_ALARM.fetch_min(now + after, core::sync::atomic::Ordering::SeqCst);
    }
    (if old.0 == 0 { 0 } else { old.0.saturating_sub(now).max(1) }, old.1)
}

// desktop เรียกทุกรอบ: มีนาฬิกาของใครดังหรือยัง
pub fn ring_alarms() {
    use core::sync::atomic::Ordering;
    let now = ticks();
    if now < NEXT_ALARM.load(Ordering::Relaxed) {
        return;
    }
    NEXT_ALARM.store(u64::MAX, Ordering::SeqCst); // ตั้งใหม่จากที่เหลือข้างล่าง
    let mut stop = Vec::new();
    for s in STATES.lock().iter_mut().filter(|s| s.ended.is_none() && s.alarm.0 != 0) {
        if s.alarm.0 <= now {
            s.alarm.0 = if s.alarm.1 == 0 { 0 } else { now + s.alarm.1 };
            if post(s, 14, Sender::KERNEL) {
                stop.push(s.pid);
            }
        }
        if s.alarm.0 != 0 {
            NEXT_ALARM.fetch_min(s.alarm.0, Ordering::SeqCst);
        }
    }
    for pid in stop {
        let _ = tasks::stop(pid);
    }
    tasks::notify_event();
}

// หน้าต่าง terminal เปลี่ยนขนาด: โปรแกรมเต็มจอ (vi, less) ต้องรู้เพื่อเตรียมที่เก็บภาพใหม่
pub fn window_resized(pid: u32) {
    let Some(foreground) = TERMINALS.lock().iter().find(|t| t.id == pid).map(|t| t.foreground) else { return };
    for s in STATES.lock().iter_mut().filter(|s| s.terminal == pid && s.group == foreground && s.ended.is_none()) {
        post(s, 28, Sender::KERNEL); // SIGWINCH
    }
    tasks::notify_event();
}

// tkill: ส่งถึง thread เดียว (pthread_kill, raise)
fn kill_thread(target: u32, signal: u32) -> i64 {
    if signal > 64 {
        return -EINVAL;
    }
    let (me, uid) = (tasks::current_process(), tasks::cred().uid);
    let mut stop = None;
    {
        let mut all = STATES.lock();
        let Some(s) = all.iter_mut().find(|s| s.ended.is_none() && (s.pid == target || s.threads.iter().any(|t| t.id == target))) else { return -ESRCH };
        if uid != 0 && tasks::owner(s.pid) != Some(uid) {
            return -EPERM;
        }
        if signal == 0 {
            return 0;
        }
        let before = s.pending;
        if post(s, signal, Sender { code: -6, pid: me, uid, status: 0 }) && s.pid != me {
            stop = Some(s.pid);
        }
        // post จดไว้ให้ทั้งโปรแกรม: ย้ายมาเป็นของ thread นั้นตัวเดียว
        if s.pending != before {
            if let Some(t) = s.threads.iter_mut().find(|t| t.id == target) {
                s.pending = before;
                t.pending |= bit(signal);
            }
        }
    }
    if let Some(pid) = stop {
        let _ = tasks::stop(pid);
    }
    tasks::notify_event();
    0
}

// ปุ่ม Enter ต้องส่งเป็น \r ไหม: เทอร์มินัลส่ง \r เสมอ แล้วเคอร์เนลแปลงเป็น \n ให้ เว้นแต่โปรแกรมขอรับแป้นดิบ (ปิด ICRNL)
// โปรแกรมเต็มจอแยกสองตัวนี้: Claude Code และ nano ถือว่า \n คือ Ctrl+J ไม่ใช่ Enter
pub fn wants_return(pid: u32) -> bool {
    const ICRNL: u32 = 0x100;
    terminal(pid, |t| u32_at(&t.settings, 0).unwrap_or(ICRNL) & ICRNL == 0 && u32_at(&t.settings, LFLAG).unwrap_or(2) & 2 == 0).unwrap_or(false)
}

// กด Ctrl+C ในหน้าต่าง terminal ของโปรแกรม pid คืน false = ไม่ใช่โปรแกรม Linux
pub fn interrupt(pid: u32) -> bool {
    let Some((flags, foreground)) = TERMINALS.lock().iter().find(|t| t.id == pid).map(|t| (u32_at(&t.settings, LFLAG).unwrap_or(1), t.foreground)) else { return false };
    if flags & 1 == 0 {
        process::send_input(pid, "\u{3}"); // โปรแกรมขอรับเป็นแป้นธรรมดา (shell ตอนรอคำสั่ง, vi)
        return true;
    }
    let mut stop = Vec::new();
    let mut found = false;
    for s in STATES.lock().iter_mut().filter(|s| s.terminal == pid && s.group == foreground && s.ended.is_none()) {
        found = true;
        if post(s, SIGINT, Sender::KERNEL) {
            stop.push(s.pid);
        }
    }
    for id in stop {
        let _ = tasks::stop(id);
    }
    tasks::notify_event();
    found
}

const EINTR_RAW: u64 = -EINTR as u64;
const FRAME: u64 = 8 + 40 + 256 + 128 + 128 + crate::avx::AREA as u64; // ที่อยู่กลับ, หัว ucontext, รีจิสเตอร์, mask, siginfo, FPU

// ก่อนกลับไปหาโปรแกรม: มี signal รออยู่ไหม
fn deliver(context: &mut Context, number: u64) {
    let (signal, action, mask, sender) = {
        thread(|_| ()); // ให้แน่ใจว่ามีชื่ออยู่ในรายการ
        let id = tasks::current_id();
        let next = state(|s| {
            let t = s.threads.iter_mut().find(|t| t.id == id)?;
            let ready = (s.pending | t.pending) & !t.blocked;
            if ready == 0 {
                return None;
            }
            // ที่เกิดจากคำสั่งของ thread นี้เองต้องไปก่อน (รีจิสเตอร์ยังเป็นของตอนนั้น)
            const OWN: u64 = bit(4) | bit(5) | bit(SIGBUS) | bit(8) | bit(SIGSEGV) | bit(SIGSYS);
            let signal = if ready & OWN != 0 { ready & OWN } else { ready }.trailing_zeros() + 1;
            if t.pending & bit(signal) != 0 { t.pending &= !bit(signal) } else { s.pending &= !bit(signal) }
            let action = s.actions[signal as usize];
            let before = t.before_suspend.take();
            let mask = before.unwrap_or(t.blocked);
            if action.handler <= 1 {
                t.blocked = mask;
            } else {
                t.blocked |= action.mask | if action.flags & 0x4000_0000 == 0 { bit(signal) } else { 0 };
                if action.flags & 0x8000_0000 != 0 {
                    s.actions[signal as usize].handler = 0; // ใช้ครั้งเดียว
                }
            }
            Some((signal, action, mask, s.senders[signal as usize]))
        });
        match next {
            Some(n) => n,
            None => return,
        }
    };
    if action.handler <= 1 {
        if action.handler == 0 && !harmless(signal) || signal == SIGKILL {
            leave(signal);
        }
        return;
    }
    let f = &mut context.frame;
    if f.rax == EINTR_RAW && action.flags & 0x1000_0000 != 0 && matches!(number, 0 | 1 | 19 | 20 | 61) {
        // SA_RESTART: ให้โปรแกรมทำ system call เดิมซ้ำเองหลังฟังก์ชันของมันจบ (คำสั่ง syscall ยาว 2 ไบต์)
        f.rax = number;
        f.rip -= 2;
    }
    let (alt, fault) = thread(|t| (t.alt, t.fault));
    let on_alt = f.rsp > alt.0 && f.rsp <= alt.0 + alt.1;
    // SA_ONSTACK: ใช้ stack สำรอง (รับ SIGSEGV ตอน stack หลักเต็มได้)
    let from = if action.flags & 0x0800_0000 != 0 && alt.1 >= FRAME + 1024 && !on_alt { alt.0 + alt.1 } else { f.rsp - 128 };
    // วางรีจิสเตอร์เดิมไว้บน stack ของโปรแกรม (ข้าม 128 ไบต์ที่ ABI ให้ใช้ได้โดยไม่บอก) แล้วไปที่ฟังก์ชัน
    let at = (from - FRAME) & !15;
    let at = at - 8; // ตอนเข้าฟังก์ชัน rsp ต้อง = 8 (mod 16)
    let mut b = alloc::vec![0u8; FRAME as usize];
    let registers = [f.r8, f.r9, f.r10, f.r11, f.r12, f.r13, f.r14, f.r15, f.rdi, f.rsi, f.rbp, f.rbx, f.rdx, f.rax, f.rcx, f.rsp, f.rip, f.rflags];
    b[..8].copy_from_slice(&action.restorer.to_le_bytes());
    b[48..48 + 144].copy_from_slice(&words(&registers));
    b[304..312].copy_from_slice(&mask.to_le_bytes());
    let sender = Sender { pid: cage::shown(sender.pid), ..sender };
    b[432..560].copy_from_slice(&sender.info(signal));
    if let Some((data, call, at)) = thread(|t| if signal == SIGSYS { t.trap.take() } else { None }) {
        b[436..440].copy_from_slice(&data.to_le_bytes()); // si_errno = ค่าที่ตัวกรองแนบมา
        b[440..444].copy_from_slice(&1u32.to_le_bytes()); // SYS_SECCOMP
        b[448..456].copy_from_slice(&at.to_le_bytes());
        b[456..460].copy_from_slice(&call.to_le_bytes());
        b[460..464].copy_from_slice(&0xC000_003Eu32.to_le_bytes());
    }
    if matches!(signal, SIGSEGV | SIGBUS) {
        b[440..444].copy_from_slice(&1u32.to_le_bytes()); // si_code
        b[448..456].copy_from_slice(&fault.to_le_bytes()); // si_addr
        b[48 + 22 * 8..48 + 23 * 8].copy_from_slice(&fault.to_le_bytes()); // cr2
    }
    b[560..].copy_from_slice(&context.fx);
    if put(at, &b) < 0 {
        leave(SIGSEGV);
    }
    f.rsp = at;
    f.rip = action.handler;
    f.rdi = signal as u64;
    f.rsi = at + 432;
    f.rdx = at + 8;
    f.rax = 0;
    f.rflags = 0x202;
}

// โปรแกรมแตะหน่วยความจำที่ใช้ไม่ได้: มีฟังก์ชันรับไว้ไหม (false = ไม่มี ปิดโปรแกรมได้เลย)
pub fn memory_signal(context: &mut Context, address: u64, bus: bool) -> bool {
    let signal = if bus { SIGBUS } else { SIGSEGV };
    let ready = state(|s| s.actions[signal as usize].handler > 1) && thread(|t| {
        t.fault = address;
        let ready = t.blocked & bit(signal) == 0;
        t.pending |= if ready { bit(signal) } else { 0 };
        ready
    });
    if ready {
        deliver(context, u64::MAX);
    } else {
        state(|s| { s.killed.get_or_insert(signal); }); // แม่ที่ wait อยู่จะเห็นว่าตายเพราะ signal ไหน
    }
    ready
}

// system call ใช้หน่วยความจำของโปรแกรมที่หายไประหว่างทาง: ได้ SIGSEGV เมื่อ system call นี้จบ
pub fn bad_memory() {
    let pid = tasks::current_process();
    match STATES.lock().iter_mut().find(|s| s.pid == pid) {
        Some(s) => s.pending |= bit(SIGSEGV),
        None => { let _ = tasks::stop(pid); }
    }
}

// RAM หมด ตัวนี้ถูกเลือกให้ปิด
pub fn killed_for_memory(pid: u32) {
    if let Some(s) = STATES.lock().iter_mut().find(|s| s.pid == pid) {
        s.killed.get_or_insert(SIGKILL);
    }
}

// ฟังก์ชันรับ signal จบแล้ว (libc เรียก rt_sigreturn): เอารีจิสเตอร์เดิมกลับมา
fn signal_return(context: &mut Context) {
    let Some(b) = user_slice(context.frame.rsp - 8, FRAME) else { leave(SIGSEGV) };
    let b = b.to_vec();
    let v = |i: usize| u64_at(&b, 48 + i * 8).unwrap_or(0);
    let f = &mut context.frame;
    (f.r8, f.r9, f.r10, f.r11, f.r12, f.r13, f.r14, f.r15) = (v(0), v(1), v(2), v(3), v(4), v(5), v(6), v(7));
    (f.rdi, f.rsi, f.rbp, f.rbx, f.rdx, f.rax, f.rcx, f.rsp, f.rip) = (v(8), v(9), v(10), v(11), v(12), v(13), v(14), v(15), v(16));
    // ข้อมูลนี้โปรแกรมแก้ได้: อย่าให้มันได้สิทธิ์เกิน ring 3 หรือทำให้เคอร์เนลเกิด exception ตอนคืนค่า
    f.rflags = v(17) & 0xCD5 | 0x202;
    f.cs = crate::gdt::USER_CODE_SELECTOR as u64;
    f.ss = crate::gdt::USER_DATA_SELECTOR as u64;
    if !in_user(f.rip, 1) {
        leave(SIGSEGV);
    }
    context.fx.copy_from_slice(&b[560..560 + crate::avx::AREA]);
    crate::avx::sanitize(&mut context.fx);
    let mask = u64_at(&b, 304).unwrap_or(0);
    thread(|t| t.blocked = mask & !bit(SIGKILL));
}

fn signal_action(signal: u64, new: u64, old: u64) -> i64 {
    if !(1..=64).contains(&signal) || (new != 0 && matches!(signal, 9 | 19)) {
        return -EINVAL;
    }
    let value = match new {
        0 => None,
        _ => match user_slice(new, 32) {
            Some(b) => {
                let v = |i: usize| u64_at(&b, i * 8).unwrap_or(0);
                Some(Action { handler: v(0), flags: v(1), restorer: v(2), mask: v(3) })
            }
            None => return -EFAULT,
        },
    };
    let before = state(|s| {
        let before = s.actions[signal as usize];
        if let Some(value) = value {
            s.actions[signal as usize] = value;
            if value.handler == 1 {
                s.pending &= !bit(signal as u32);
            }
        }
        before
    });
    if old == 0 { 0 } else { put(old, &words(&[before.handler, before.flags, before.restorer, before.mask])) }
}

fn signal_mask(how: u64, new: u64, old: u64) -> i64 {
    let value = match new {
        0 => None,
        _ => match user_slice(new, 8) {
            Some(b) => u64_at(&b, 0),
            None => return -EFAULT,
        },
    };
    let before = thread(|t| {
        let before = t.blocked;
        if let Some(v) = value {
            t.blocked = match how {
                0 => before | v,
                1 => before & !v,
                _ => v,
            } & !bit(SIGKILL);
        }
        before
    });
    if old == 0 { 0 } else { put(old, &before.to_le_bytes()) }
}

// ---------- fork, exec, wait ----------

// ธงของ clone
const SHARE_MEMORY: u64 = 0x100; // CLONE_VM
const WAIT_FOR_EXEC: u64 = 0x4000; // CLONE_VFORK

// ids = ที่อยู่ที่ให้เขียนหมายเลขลูก: (ในแม่ CLONE_PARENT_SETTID / pidfd, ในลูก CLONE_CHILD_SETTID)
fn fork(context: &Context, flags: u64, stack: u64, ids: (u64, u64), tls: Option<u64>) -> i64 {
    let (cage, caged) = match cage::for_child(flags) {
        Ok(c) => c,
        Err(e) => return e,
    };
    tasks::reap(); // คืนหน่วยความจำของลูกที่จบไปแล้วก่อน
    sweep();
    let Some(space) = tasks::current_space() else { return -ENOMEM };
    // vfork: ลูกยืมหน่วยความจำของแม่ทั้งก้อนแล้วรีบ exec แม่หลับรอ จึงไม่ต้องก๊อปแม้แต่ตารางหน้า (system(), posix_spawn ใช้ทางนี้)
    let share = flags & SHARE_MEMORY != 0;
    // fork: ลูกใช้หน้า RAM เดียวกับเราทั้งหมดไปก่อน ใครเขียนหน้าไหนค่อยได้สำเนาของหน้านั้น (copy-on-write)
    let copy = if share { space.clone() } else { Space::new(space.with(|m| m.duplicate()), true) };
    vm::room_for_task(tasks::USER_STACK);
    let mut child = *context;
    child.frame.rax = 0; // ลูกได้ 0 แม่ได้ pid ของลูก: วิธีที่โค้ดเดียวกันรู้ว่าตัวเองเป็นใคร
    if stack != 0 {
        child.frame.rsp = stack;
    }
    let (mask, alt, filter) = thread(|t| (t.blocked, t.alt, t.filter.clone()));
    let mut new = state(|s| s.clone());
    let pid = tasks::reserve_id();
    let own_name = cage::name(&cage, pid); // หมายเลขที่ลูกเห็นตัวเอง
    // libc จำหมายเลขของตัวเองไว้ในหน่วยความจำ: ต้องเปลี่ยนในสำเนาของลูกก่อนที่มันจะเริ่มทำ
    if flags & 0x100_0000 != 0 && in_user(ids.1, 4) {
        let _ = copy.write(ids.1, &own_name.to_le_bytes(), 0);
    }
    if flags & 0x10_0000 != 0 && put(ids.0, &cage::shown(pid).to_le_bytes()) < 0 {
        return -EFAULT;
    }
    // ถือตาราง STATES ไว้จนลงทะเบียนลูกเสร็จ: ลูกอาจเริ่มทำงานบนคอร์อื่นทันที แล้วต้องหาข้อมูลตัวเองเจอ
    let mut all = STATES.lock();
    match tasks::spawn_process(pid, child, copy, tls.unwrap_or_else(tasks::fs_base), caged) {
        Ok(()) => {
            new.parent = new.pid;
            new.pid = pid;
            new.cage = cage;
            if flags & 0x200 == 0 {
                new.fs = pid; // ไม่ได้ขอ CLONE_FS: มีราก/โฟลเดอร์ปัจจุบันของตัวเอง
            }
            new.pending = 0;
            // ลูกมี thread เดียว = สำเนาของคนที่เรียก fork
            new.threads = alloc::vec![Thread { id: pid, blocked: mask, alt: if share { (0, 0) } else { alt }, filter, ..Thread::default() }];
            new.killed = None;
            new.alarm = (0, 0);
            (new.children_time, new.time, new.death_signal) = (0, 0, 0);
            new.borrowed = flags & WAIT_FOR_EXEC != 0;
            all.push(new);
        }
        Err(why) => {
            drop(all);
            cage::forget(&cage, pid);
            close_all(core::mem::take(&mut new.fds));
            return match why {
                tasks::ThreadError::Full => -EAGAIN,
                tasks::ThreadError::NoMemory => -ENOMEM,
            };
        }
    }
    drop(all);
    if flags & 0x1000 != 0 {
        let fd = more::open_process(pid, 0); // CLONE_PIDFD
        put(ids.0, &(fd as u32).to_le_bytes());
    }
    while flags & WAIT_FOR_EXEC != 0 && !tasks::should_stop() {
        let seen = tasks::event_count();
        sweep();
        if !STATES.lock().iter().any(|s| s.pid == pid && s.borrowed) {
            break;
        }
        tasks::wait_event(seen, u64::MAX);
    }
    pid as i64
}

// clone แบบ CLONE_THREAD: thread ใหม่ในโปรแกรมเดิม เริ่มที่คำสั่งถัดไปเหมือนกัน แต่ใช้ stack ที่ให้มา
fn new_thread(context: &Context, flags: u64, stack: u64, parent_id: u64, child_id: u64, tls: u64) -> i64 {
    let write = |on: u64, at: u64| if flags & on != 0 { at } else { 0 };
    let ids = [write(0x10_0000, parent_id), write(0x100_0000, child_id)]; // SETTID ของแม่ / ของลูก
    let clear = write(0x20_0000, child_id);
    if stack == 0 || ids.into_iter().chain([clear]).any(|a| a != 0 && (a % 4 != 0 || user_room(a, 4).is_none())) {
        return -EINVAL;
    }
    vm::room_for_task(tasks::USER_STACK);
    let (cage, filter) = (state(|s| s.cage.clone()), thread(|t| t.filter.clone())); // ลูกได้กรงและตัวกรองเดียวกัน
    let mut child = *context;
    child.frame.rax = 0;
    child.frame.rsp = stack;
    let tls = if flags & 0x80000 != 0 { tls } else { tasks::fs_base() };
    let blocked = thread(|t| t.blocked);
    let pid = tasks::current_process();
    let mut all = STATES.lock(); // ถือไว้จนลงทะเบียนเสร็จ (เหตุผลเดียวกับ fork)
    match tasks::clone_thread(child, tls, clear, ids, |id| cage::name(&cage, id)) {
        Ok(id) => {
            if let Some(s) = all.iter_mut().find(|s| s.pid == pid) {
                s.threads.push(Thread { id, blocked, filter, ..Thread::default() });
            }
            id as i64
        }
        Err(tasks::ThreadError::Full) => -EAGAIN,
        Err(tasks::ThreadError::NoMemory) => -ENOMEM,
    }
}

// exit (60) = จบแค่ thread นี้ ตัวสุดท้ายจบ = โปรแกรมจบ
fn leave_thread(status: u32) -> ! {
    let id = tasks::current_id();
    if tasks::thread_count() > 1 {
        let cage = state(|s| {
            s.threads.retain(|t| t.id != id);
            s.cage.clone()
        });
        if id != tasks::current_process() {
            cage::forget(&cage, id);
            tasks::end_thread();
        }
        // thread แรกถือ pid และผลของทั้งโปรแกรมอยู่: บอกคนที่รอว่าจบแล้ว แต่ตัวงานรอจนตัวอื่นจบหมด
        let clear = tasks::set_clear_tid(0);
        if clear != 0 {
            put(clear, &0u32.to_le_bytes());
            tasks::futex_wake((tasks::current_process(), clear), usize::MAX);
        }
        while tasks::thread_count() > 1 {
            if tasks::should_stop() {
                stopped();
            }
            tasks::sleep(1);
        }
    }
    leave(status)
}

enum Which {
    Any,
    Program(u32),
    Group(u32),
}

struct Finished {
    pid: u32,
    shown: u32, // หมายเลขที่แม่เห็น
    status: u32,
    time: u64, // เวลา CPU ที่ใช้ไปทั้งหมด (นาโนวินาที)
}

// รอลูกตัวไหนก็ได้ในกลุ่มที่บอกให้จบ no_wait = ยังไม่มีใครจบก็กลับเลย (None), keep = แค่ดู ยังไม่เก็บศพ
fn wait_child(which: Which, no_wait: bool, keep: bool) -> Result<Option<Finished>, i64> {
    let me = tasks::current_process();
    let mine = state(|s| s.cage.clone());
    loop {
        let seen = tasks::event_count();
        sweep();
        let mut any = false;
        {
            let mut all = STATES.lock();
            let mut done = None;
            for (i, s) in all.iter().enumerate().filter(|(_, s)| s.parent == me) {
                let hit = match which {
                    Which::Any => true,
                    Which::Program(pid) => s.pid == pid,
                    Which::Group(group) => s.group == group,
                };
                any |= hit;
                if hit && s.ended.is_some() {
                    done = Some(i);
                    break;
                }
            }
            if let Some(i) = done {
                let shown = if mine.pids.is_none() { all[i].pid } else { cage::shown_by(&mine, all[i].pid) };
                let found = Finished { pid: all[i].pid, shown, status: all[i].ended.unwrap_or(0), time: all[i].time + all[i].children_time };
                if keep {
                    return Ok(Some(found));
                }
                let gone = all.swap_remove(i);
                drop(all);
                cage::forget(&gone.cage, found.pid);
                drop(gone);
                state(|s| s.children_time += found.time);
                tasks::clear_away(found.pid);
                return Ok(Some(found));
            }
        }
        if !any {
            return Err(-ECHILD);
        }
        if no_wait {
            return Ok(None);
        }
        wait(seen, u64::MAX)?;
    }
}

fn wait4(target: i32, status: u64, options: u64, usage: u64) -> i64 {
    let which = match target {
        1.. => Which::Program(target as u32),
        -1 => Which::Any,
        0 => Which::Group(state(|s| s.group)),
        _ => Which::Group(target.unsigned_abs()),
    };
    match wait_child(which, options & 1 != 0, false) {
        Ok(Some(d)) => {
            if status != 0 && put(status, &d.status.to_le_bytes()) < 0 || usage != 0 && put(usage, &more::usage_bytes(d.time)) < 0 {
                return -EFAULT;
            }
            d.shown as i64
        }
        Ok(None) => 0, // WNOHANG
        Err(e) => e,
    }
}

// รายการ pointer ไปข้อความ จบด้วย 0 (argv, envp)
fn text_list(mut address: u64) -> Result<Vec<String>, i64> {
    let mut out: Vec<String> = Vec::new();
    let mut total = 0;
    while address != 0 {
        let pointer = u64_at(&user_slice(address, 8).ok_or(-EFAULT)?, 0).unwrap_or(0);
        if pointer == 0 {
            break;
        }
        let text = text_at(pointer)?;
        total += text.len() + 9;
        if total > 400_000 {
            return Err(-E2BIG);
        }
        out.push(text);
        address += 8;
    }
    Ok(out)
}

// คำสั่งจาก Linux Tools ไม่มีไฟล์อยู่ใน /bin จริง: ถ้าโปรแกรมถามหา /bin/grep ให้ชี้ไปที่ตัวที่ติดตั้งไว้
fn command_file(path: &str) -> Option<String> {
    let folder = fs::parent(path);
    if !matches!(folder, "bin" | "usr/bin" | "sbin" | "usr/sbin") || FS.lock().exists(path) {
        return None;
    }
    let name = fs::base_name(path);
    crate::apps::commands().into_iter().find(|(n, _)| n == name).map(|(_, p)| p)
}

// คืน (cr3, จุดเริ่ม, rsp) ของโปรแกรมใหม่ เมื่อเปลี่ยนตัวเรียบร้อยแล้ว
fn exec(path: u64, argv: u64, envp: u64) -> Result<(u64, u64, u64), i64> {
    if tasks::thread_count() > 1 {
        serial_println!("linux: exec while other threads are running is not supported yet");
        return Err(-EAGAIN);
    }
    let mut path = settle(path_at(HERE, path)?);
    let mut argv = text_list(argv)?;
    let envp = text_list(envp)?;
    let root = state(|s| s.root.clone());
    match proc::node(&path) {
        Some(Node::Opened(Object::File(f))) => path = f.lock().path.clone(), // ของที่ fd ชี้อยู่ (fexecve ผ่าน /proc/self/fd/N)
        Some(Node::Link(_, Some(to))) => path = to, // /proc/self/exe = รันตัวเองอีกตัว (Chromium สร้างลูกแบบนี้)
        _ => {}
    }
    // pip เรียกตัวโหลดของ musl ตรง ๆ เพื่อถามรุ่น: ใช้ตัวที่อยู่ข้างโปรแกรมที่รันอยู่ ถ้า /lib ไม่มี
    if path.starts_with("lib/ld-musl-") && !FS.lock().exists(&path) {
        path = loader_near(&state(|s| s.exe.clone()), &path);
    }
    let mut file;
    let mut hops = 0;
    loop {
        if let Some(real) = command_file(&path) {
            path = real;
        }
        FS.lock().check(&path, fs::X).map_err(errno)?;
        file = Arc::new(fs::open_handle(&path).map_err(errno)?);
        let mut data = [0u8; 256];
        let n = file.read(0, &mut data).map_err(errno)?;
        let data = &data[..n];
        if !data.starts_with(b"#!") {
            break;
        }
        // สคริปต์: บรรทัดแรกบอกว่าให้โปรแกรมไหนอ่าน "#!/bin/sh -e" → /bin/sh -e ไฟล์นี้ ตัวเลือกเดิม...
        hops += 1;
        if hops > 4 {
            return Err(-ENOEXEC);
        }
        let line = data[2..].split(|&b| b == b'\n').next().unwrap_or(&[]);
        let line = String::from_utf8_lossy(line);
        let mut parts = line.trim().splitn(2, char::is_whitespace);
        let reader = String::from(parts.next().unwrap_or(""));
        let mut args = alloc::vec![reader.clone()];
        args.extend(parts.next().map(|p| String::from(p.trim())));
        args.push(format!("/{}", seen(&root, &path)));
        args.extend(argv.into_iter().skip(1));
        argv = args;
        path = settle(rooted(&root, &fs::resolve("", &reader)));
    }
    if argv.is_empty() {
        argv.push(String::from(fs::base_name(&path)));
    }
    let line: Vec<u8> = argv.iter().flat_map(|a| [a.as_bytes(), b"\0"].concat()).collect();
    let image = build(&file, &path, &root, &argv, &envp).map_err(|why| {
        serial_println!("linux: exec {}: {}", path, why);
        -ENOEXEC
    })?;
    // /proc/self/exe = ที่อยู่จริงของโปรแกรม ไม่ใช่ทางลัดที่ใช้เปิด: โปรแกรมหาไฟล์ของตัวเองจากตรงนี้ (Discord)
    let exe = FS.lock().real(&path, true).into_owned();
    // ผ่านจุดนี้แล้วล้มเหลวไม่ได้อีก
    let space = image.space;
    let closed = state(|s| {
        s.exe = exe;
        s.line = Arc::from(line);
        if s.ids.user[1] != 0 {
            s.cage.caps = 0; // สิทธิ์พิเศษไม่ติดไปกับโปรแกรมใหม่
        }
        (s.brk_start, s.brk) = (image.brk, image.brk);
        s.threads.iter_mut().for_each(|t| t.alt = (0, 0));
        // ฟังก์ชันรับ signal อยู่ในโปรแกรมเก่า ใช้ไม่ได้แล้ว (ที่สั่งไม่สนใจไว้ยังไม่สนใจต่อ)
        s.actions.iter_mut().filter(|a| a.handler > 1).for_each(|a| *a = Action::default());
        s.fds.iter_mut().filter(|f| f.as_ref().is_some_and(|f| f.cloexec)).map(|f| f.take()).collect::<Vec<_>>()
    });
    closed.iter().flatten().for_each(|f| unlock_closed(&f.object.0));
    close_all(closed);
    tasks::rename(fs::base_name(&argv[0]));
    let cr3 = space.cr3;
    drop(tasks::swap_space(space));
    if state(|s| core::mem::replace(&mut s.borrowed, false)) {
        tasks::notify_event(); // แม่ที่ให้ยืมหน่วยความจำทำต่อได้แล้ว
    }
    Ok((cr3, image.start, image.stack))
}

// ช่องส่งค่ากว้าง 64 บิตเสมอ แต่ค่าที่ภาษา C เรียกว่า int มีแค่ 32 บิตล่าง ครึ่งบนเป็นขยะได้ (compiler ไม่ล้างให้)
// เคอร์เนลต้องตัดเอง ไม่งั้นไฟล์หมายเลข 4 กลายเป็น 0x500000004 | บิตที่ i = ช่องที่ i: (มีเครื่องหมาย, ไม่มีเครื่องหมาย)
fn narrow(number: u64, mut values: [u64; 6]) -> [u64; 6] {
    let (signed, unsigned) = match number {
        0 | 1 | 3 | 5 | 17..=20 | 32 | 42 | 43 | 49 | 51 | 52 | 74 | 75 | 77 | 78 | 81 | 91 | 93 | 217 | 221 | 229 | 258 | 259 | 261 | 267 | 268 | 287 | 295 | 296 | 306 => (0b1, 0),
        8 | 46 | 47 | 61 | 263 | 269 => (0b1, 0b100),
        9 => (0b1_0000, 0b1100),
        10 | 28 | 318 => (0, 0b100),
        16 | 48 | 62 | 72 | 73 | 200 | 203 | 204 | 230 | 285 | 286 | 302 | 424 | 434 => (0b1, 0b10),
        33 | 40 | 50 => (0b11, 0),
        292 | 438 => (0b11, 0b100),
        41 | 53 | 436 => (0, 0b111),
        44 | 45 | 262 | 280 | 282 | 288 | 289 => (0b1, 0b1000),
        54 => (0b1, 0b1_0110),
        55 => (0b1, 0b110),
        7 => (0b100, 0),
        234 => (0b11, 0b100),
        247 => (0b10, 0b1001),
        202 => (0, 0b10_0110),
        97 | 157 | 160 | 14 | 291 => (0, 0b1),
        228 => (0b1, 0),
        13 => (0, 0b1),
        140 | 141 => (0b110, 0b1),
        232 | 281 => (0b1101, 0),
        233 => (0b101, 0b10),
        257 | 299 | 307 | 332 | 439 | 452 => (0b1, 0b1100),
        260 => (0b1, 0b1_1100),
        264 | 275 | 326 => (0b101, 0),
        265 | 316 => (0b101, 0b1_0000),
        266 => (0b10, 0),
        283 | 290 | 317 => (0, 0b11),
        272 => (0, 0b1),
        293 | 319 => (0, 0b10),
        _ => (0, 0),
    };
    for (i, v) in values.iter_mut().enumerate() {
        if signed >> i & 1 != 0 {
            *v = *v as i32 as i64 as u64;
        } else if unsigned >> i & 1 != 0 {
            *v = *v as u32 as u64;
        }
    }
    values
}

// เครื่องมือหาบั๊ก (แบบ strace): build ด้วย env MYOS_TRACE=ชื่อโปรแกรม แล้วทุก system call ของมันออกทาง serial
// (MYOS_LINE=คำ = เฉพาะตัวที่บรรทัดคำสั่งมีคำนี้ เช่น --type=renderer)
// serial ช้า: MYOS_CALLS=errors = เฉพาะที่ล้มเหลว (ไม่นับ EAGAIN กับ ENOENT ที่เป็นเรื่องปกติ), MYOS_CALLS=9,59 = เฉพาะเลขเหล่านี้
fn trace_after(number: u64, args: [u64; 5], result: i64) {
    let shown = match option_env!("MYOS_CALLS") {
        None => true,
        Some("errors") => (-4095..0).contains(&result) && !matches!(-result, 2 | 11 | 110),
        Some(list) => list.split(',').any(|n| n.parse() == Ok(number)),
    };
    if shown {
        let path = if matches!(number, 59 | 257 | 262 | 267 | 269 | 332 | 439 | 89 | 21) { text_at(args[matches!(number, 257 | 262 | 267 | 269 | 332 | 439) as usize]).unwrap_or_default() } else { String::new() };
        serial_println!("[{} {}] {}({:x}, {:x}, {:x}, {:x}, {:x}) = {} {}", crate::pic::ticks(), tasks::current_id(), number, args[0], args[1], args[2], args[3], args[4], result, path);
    }
}

// ทางเข้าของทุก system call จากโปรแกรม Linux
pub fn system_call(context: &mut Context) {
    let f = &context.frame;
    let (number, a, b, c, d, e) = (f.rax, f.rdi, f.rsi, f.rdx, f.r10, f.r8);
    let traced = option_env!("MYOS_TRACE").is_some_and(|name| {
        state(|s| s.exe.ends_with(name) && option_env!("MYOS_LINE").map_or(true, |word| s.line.windows(word.len()).any(|w| w == word.as_bytes())))
    });
    if traced && option_env!("MYOS_CALLS").is_none() {
        serial_println!("[{} {}] {}({:x}, {:x}, {:x}, {:x}, {:x})", crate::pic::ticks(), tasks::current_id(), number, a, b, c, d, e);
    }
    let caged = tasks::caged();
    let raw = [a, b, c, d, e, f.r9];
    let args = if !caged { raw } else {
        match cage::check(number, raw, f.rip) {
            cage::Verdict::Go(args) => args,
            cage::Verdict::Answer(result) => {
                context.frame.rax = result as u64;
                deliver(context, number);
                return;
            }
            cage::Verdict::Trap(data) => {
                // โปรแกรมมีฟังก์ชันรับเรื่องนี้เอง (เช่น ส่งต่อให้ตัวแม่เปิดไฟล์ให้) ไม่มี = จบ
                let rip = context.frame.rip;
                context.frame.rax = number;
                let ready = state(|s| s.actions[SIGSYS as usize].handler > 1) && thread(|t| {
                    let free = t.blocked & bit(SIGSYS) == 0;
                    if free {
                        t.trap = Some((data, number as u32, rip));
                        t.pending |= bit(SIGSYS);
                    }
                    free
                });
                if !ready {
                    leave(SIGSYS);
                }
                deliver(context, u64::MAX);
                return;
            }
            cage::Verdict::Kill => leave(SIGSYS),
        }
    };
    let [a, b, c, d, e, sixth] = args;
    let result = match number {
        15 => {
            signal_return(context);
            deliver(context, u64::MAX);
            return;
        }
        57 => fork(context, 0, 0, (0, 0), None),
        58 => fork(context, SHARE_MEMORY | WAIT_FOR_EXEC, 0, (0, 0), None),
        // clone: CLONE_THREAD = ขอ thread ที่เหลือคือโปรแกรมใหม่
        56 if a & 0x10000 != 0 => new_thread(context, a, b, c, d, e),
        56 => fork(context, a, b, (c, d), (a & 0x80000 != 0).then_some(e)),
        59 => match exec(a, b, c) {
            Ok((cr3, start, stack)) => process::jump(cr3, start, stack),
            Err(e) => e,
        },
        _ => {
            let [a, b, c, d, e, f] = narrow(number, [a, b, c, d, e, sixth]);
            handle(number, a, b, c, d, e, f)
        }
    };
    let result = if caged { cage::after(number, result) } else { result };
    if traced {
        trace_after(number, [a, b, c, d, e], result);
    }
    context.frame.rax = result as u64;
    deliver(context, number);
}

// ---------- โหลดโปรแกรม ----------

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

// ไฟล์นี้เป็นโปรแกรม Linux ไหม: ELF แบบ "วางที่ไหนก็ได้" (ชนิด 3) หรือลิงก์ไว้นอกพื้นที่ของโปรแกรมเรา
pub fn is_linux(elf: &[u8]) -> bool {
    elf.starts_with(b"\x7fELF\x02") && u16_at(elf, 0x12) == Some(0x3E) && (u16_at(elf, 0x10) == Some(3) || u64_at(elf, 0x18).is_some_and(|e| e < USER_BASE))
}

struct Image {
    entry: u64,
    base: u64,
    headers: u64, // ที่อยู่ของ program header ในหน่วยความจำ (libc อ่านเอง)
    count: u64,
    end: u64,
    interpreter: Option<String>,
}

// อ่านท่อนหนึ่งของไฟล์ (หัว ELF) ไม่ครบ = ไฟล์เสีย
fn piece(file: &fs::Handle, at: u64, length: u64) -> Option<Vec<u8>> {
    if length > 1 << 20 {
        return None;
    }
    let mut out = alloc::vec![0u8; length as usize];
    (file.read(at as usize, &mut out).ok()? == out.len()).then_some(out)
}

// วาง ELF หนึ่งไฟล์ไว้ที่ base: แค่จดว่าช่วงไหนมาจากส่วนไหนของไฟล์ เนื้อจริงมาตอนโปรแกรมแตะ
// ส่วนที่ไม่ถูกเขียน (โค้ด) ทุกโปรแกรมที่เปิดไฟล์เดียวกันใช้ RAM ก้อนเดียว
fn place(space: &Space, file: &Arc<fs::Handle>, name: &str, base: u64) -> Result<Image, &'static str> {
    const BAD: &str = "damaged ELF file";
    let elf = piece(file, 0, 64).ok_or(BAD)?;
    // ชนิด 2 = ที่อยู่ในไฟล์คือที่อยู่จริง ย้ายไม่ได้ (build เตรียมช่วงล่างไว้ให้แล้ว), 3 = วางที่ base
    let base = match u16_at(&elf, 0x10) {
        Some(3) => base,
        Some(2) if space.low != 0 => 0,
        _ => return Err(BAD),
    };
    let (entry, phoff) = (u64_at(&elf, 0x18).ok_or(BAD)?, u64_at(&elf, 0x20).ok_or(BAD)?);
    let (size, count) = (u16_at(&elf, 0x36).ok_or(BAD)? as usize, u16_at(&elf, 0x38).ok_or(BAD)? as usize);
    if size != 56 || count > 64 {
        return Err(BAD);
    }
    let table = piece(file, phoff, count as u64 * 56).ok_or(BAD)?;
    let name: Arc<str> = Arc::from(name);
    let mut image = Image { entry: base.checked_add(entry).ok_or(BAD)?, base, headers: 0, count: count as u64, end: base, interpreter: None };
    for ph in table.chunks_exact(56) {
        let (kind, flags, offset, address) = (u32_at(ph, 0).ok_or(BAD)?, u32_at(ph, 4).ok_or(BAD)?, u64_at(ph, 8).ok_or(BAD)?, u64_at(ph, 16).ok_or(BAD)?);
        let (in_file, in_memory) = (u64_at(ph, 32).ok_or(BAD)?, u64_at(ph, 40).ok_or(BAD)?);
        match kind {
            1 if in_memory > 0 => {
                let at = base.checked_add(address).ok_or(BAD)?;
                if in_file > in_memory || in_memory > 64 << 30 || !in_user(at, in_memory) || at % PAGE != offset % PAGE || offset.checked_add(in_file).is_none_or(|e| e > file.len() as u64) {
                    return Err(BAD);
                }
                let allowed = if flags & 1 != 0 { EXEC } else { 0 } | if flags & 2 != 0 { WRITE } else { 0 } | if flags & 4 != 0 { READ } else { 0 };
                let (start, from_file, end) = (at & !(PAGE - 1), page_up(at + in_file), page_up(at + in_memory));
                space.with(|m| {
                    if in_file > 0 {
                        m.insert(start, Region { end: from_file, allowed, kind: Kind::File { handle: file.clone(), offset: offset & !(PAGE - 1), name: name.clone() }, shared: false, stack: false });
                    }
                    let rest = if in_file > 0 { from_file } else { start };
                    if end > rest {
                        m.insert(rest, Region::memory(end, allowed));
                    }
                });
                // ท้ายหน้าสุดท้ายที่มาจากไฟล์: ส่วนที่เลยข้อมูลไปต้องเป็นศูนย์ (ตัวแปรที่เริ่มเป็นศูนย์อยู่ตรงนี้)
                if in_memory > in_file && in_file > 0 && at + in_file < from_file {
                    space.write(at + in_file, &[], (from_file - at - in_file) as usize).map_err(|_| "not enough memory for this program")?;
                }
                if offset <= phoff && phoff + (count * 56) as u64 <= offset + in_file {
                    image.headers = at + (phoff - offset);
                }
                image.end = image.end.max(at + in_memory);
            }
            3 => {
                let name = piece(file, offset, in_file).ok_or(BAD)?;
                image.interpreter = Some(String::from_utf8_lossy(&name).trim_end_matches('\0').into());
            }
            _ => {}
        }
    }
    if !in_user(image.entry, 1) {
        return Err("bad entry point");
    }
    file.hold_as_program();
    Ok(image)
}

// แยกบรรทัดคำสั่งเป็นคำ ("..." และ '...' = คำเดียว)
pub fn split_words(line: &str) -> Vec<String> {
    let (mut words, mut word, mut quote, mut any) = (Vec::new(), String::new(), None, false);
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match quote {
            // \ = เอาตัวถัดไปตามตัวอักษร (ใน '...' ไม่มีความหมายพิเศษ, ใน "..." เฉพาะหน้า " และ \)
            None if c == '\\' => {
                word.extend(chars.next());
                any = true;
            }
            Some('"') if c == '\\' => match chars.next() {
                Some(next @ ('"' | '\\')) => word.push(next),
                next => {
                    word.push(c);
                    word.extend(next);
                }
            },
            Some(q) if c == q => quote = None,
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' => (quote, any) = (Some(c), true),
            None if c.is_whitespace() => {
                if any || !word.is_empty() {
                    words.push(core::mem::take(&mut word));
                }
                any = false;
            }
            None => word.push(c),
        }
    }
    if any || !word.is_empty() {
        words.push(word);
    }
    words
}

// ตัวโหลดที่มากับชุดโปรแกรม: ข้าง ๆ โปรแกรม หรือโฟลเดอร์ที่ครอบอยู่ (git/git-core/git-remote-https ใช้ตัวใน git/)
fn loader_near(exe: &str, name: &str) -> String {
    let mut folder = fs::parent(exe);
    let beside = fs::join(folder, fs::base_name(name));
    for _ in 0..3 {
        let path = fs::join(folder, fs::base_name(name));
        if FS.lock().exists(&path) {
            return path;
        }
        folder = fs::parent(folder);
    }
    beside
}

struct Program {
    space: Arc<Space>,
    start: u64,
    stack: u64,
    brk: u64,
}

// สร้างหน่วยความจำของโปรแกรมพร้อม stack ที่มี argv, ตัวแปรแวดล้อม และ auxv
fn build(file: &Arc<fs::Handle>, exe: &str, root: &str, argv: &[String], envp: &[String]) -> Result<Program, String> {
    if !piece(file, 0, 64).is_some_and(|head| is_linux(&head)) {
        return Err(String::from("not a Linux program"));
    }
    let mmap = somewhere(0x7000_0000_0000, 1 << 28);
    let fixed = piece(file, 0, 64).is_some_and(|head| u16_at(&head, 0x10) == Some(2));
    let space = Space::new(if fixed { AddressSpace::with_low(mmap) } else { AddressSpace::new(mmap) }, true);
    let program = place(&space, file, exe, somewhere(0x5555_0000_0000, 1 << 28))?;
    let (mut start, mut interpreter_base) = (program.entry, 0);
    if let Some(name) = &program.interpreter {
        // ที่มาตรฐานก่อน (/lib/...) ไม่มีก็ดูข้าง ๆ ตัวโปรแกรม: ชุดจาก App Store พกตัวโหลดมาเอง จึงติดตั้งได้โดยไม่ใช้ sudo
        let usual = rooted(root, &fs::resolve("", name));
        let path = if FS.lock().exists(&usual) { usual } else { loader_near(exe, name) };
        let loader = Arc::new(fs::open_handle(&path).map_err(|_| format!("this program needs {} (the Linux library loader), which is not installed", name))?);
        let loader = place(&space, &loader, &path, space.with(|m| m.base))?;
        (start, interpreter_base) = (loader.entry, loader.base);
    }

    // stack: ข้อความอยู่บนสุด แล้วตามด้วยตาราง pointer ที่ชี้ไปหามัน ได้ RAM ตอนแตะ และโตลงเองได้ถึง 8 MiB
    let stack_top = somewhere(USER_END - (1 << 34), 1 << 22);
    let lowest = stack_top - (2 << 20); // argv + ตัวแปรแวดล้อมยาวได้ไม่เกินนี้
    space.with(|m| m.insert(stack_top - (128 << 10), Region { stack: true, ..Region::memory(stack_top, READ | WRITE) }));
    let mut top = stack_top - 16;
    let mut put = |space: &Space, bytes: &[u8]| -> Option<u64> {
        top -= bytes.len() as u64;
        if top < lowest {
            return None;
        }
        space.write(top, bytes, 0).ok()?;
        Some(top)
    };
    const LONG: &str = "command line is too long";
    let mut text = |space: &Space, s: &str| put(space, &[s.as_bytes(), b"\0"].concat()).ok_or(LONG);
    let argv = argv.iter().map(|w| text(&space, w)).collect::<Result<Vec<_>, _>>()?;
    let envp = envp.iter().map(|w| text(&space, w)).collect::<Result<Vec<_>, _>>()?;
    let exe_text = text(&space, &format!("/{}", seen(root, exe)))?;
    let platform = text(&space, "x86_64")?;
    let mut random = [0u8; 16];
    crate::random::fill(&mut random);
    let random = put(&space, &random).ok_or(LONG)?;
    let cred = tasks::cred();
    let auxv: [(u64, u64); 17] = [
        (3, program.headers),
        (4, 56),
        (5, program.count),
        (6, PAGE),
        (7, interpreter_base),
        (8, 0),
        (9, program.entry),
        (11, cred.uid as u64),
        (12, cred.uid as u64),
        (13, cred.gid as u64),
        (14, cred.gid as u64),
        (15, platform),
        (17, TIMER_HZ),
        (23, 0), // AT_SECURE: ไม่ได้ได้สิทธิ์เพิ่มจาก setuid
        (25, random),
        (31, exe_text),
        (0, 0),
    ];
    let mut table: Vec<u64> = alloc::vec![argv.len() as u64];
    table.extend(&argv);
    table.push(0);
    table.extend(&envp);
    table.push(0);
    table.extend(auxv.iter().flat_map(|&(k, v)| [k, v]));
    let stack = (random - table.len() as u64 * 8) & !15; // ABI: ตอนเริ่ม rsp ต้องหาร 16 ลงตัว
    let bytes: Vec<u8> = table.iter().flat_map(|v| v.to_le_bytes()).collect();
    if stack < lowest {
        return Err(LONG.into());
    }
    space.write(stack, &bytes, 0).map_err(|_| "not enough memory")?;
    Ok(Program { space, start, stack, brk: somewhere(page_up(program.end), 1 << 13) })
}

// desktop บอกว่าใครล็อกอินอยู่: หน้าต่างของโปรแกรม Linux เปิดได้เฉพาะของคนนั้น
pub fn log_in(uid: u32) {
    wayland::log_in(uid);
}

pub fn log_out() {
    wayland::log_out();
}

// โปรแกรมแรกที่ terminal เปิด: เตรียมทุกอย่างแล้วคืน (address space, จุดเริ่ม, rsp) ให้ process.rs พาเข้า ring 3
pub fn prepare(elf: &[u8], path: &str, cwd: &str, line: &str) -> Result<(Arc<Space>, u64, u64), String> {
    let mut words = split_words(line);
    if words.is_empty() {
        words.push(String::from("program"));
    }
    let cred = tasks::cred();
    let root: Arc<str> = Arc::from(FS.lock().root_name(cred.root));
    let exe = if root.is_empty() { fs::resolve(cwd, path) } else { String::from(path) };
    let user = crate::users::by_uid(cred.uid);
    let (user_name, home) = user.map_or((String::from("root"), String::from("root")), |u| (u.name, u.home));
    let (vars, folders) = crate::apps::environment();
    let inside = !root.is_empty();
    wayland::open_door();
    let mut environment = alloc::vec![
        if inside { String::from("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin") } else { format!("PATH=/bin:/usr/bin:/sbin:/usr/sbin{}", folders.iter().map(|f| format!(":{}", f)).collect::<String>()) },
        format!("HOME=/{}", home),
        format!("USER={}", user_name),
        format!("LOGNAME={}", user_name),
        format!("PWD=/{}", seen(&root, cwd)),
        String::from("TERM=linux"),
        String::from("TERM_PROGRAM=MyRustOS"), // โปรแกรมที่อยากรู้ว่ารันในเทอร์มินัลไหน (fastfetch)
        String::from("LANG=C.UTF-8"),
        String::from(if inside { "SHELL=/bin/bash" } else { "SHELL=/bin/sh" }),
    ];
    if !inside {
        environment.extend(vars);
    }
    environment.extend(wayland::environment(cred.uid));
    // เปิดจากไฟล์ = ใช้ RAM ร่วมกับ page cache โปรแกรมที่ฝังมากับ OS ไม่มีไฟล์ ใช้เนื้อที่ให้มา
    let file = Arc::new(fs::open_handle(&exe).ok().filter(|h| h.len() == elf.len()).unwrap_or_else(|| fs::Handle::text(elf.to_vec())));
    let program = build(&file, &exe, &root, &words, &environment)?;
    let exe = FS.lock().real(&exe, true).into_owned(); // ที่อยู่จริง เหมือนใน exec
    let terminal = || Some(Fd::new(Object::Terminal(tasks::current_id()), 2));
    let pid = tasks::current_id();
    process::set_vt(pid);
    let mut terminals = TERMINALS.lock();
    let number = (1..).find(|n| !terminals.iter().any(|t| t.number == *n)).unwrap_or(0);
    terminals.push(Terminal { id: pid, number, foreground: pid, settings: default_settings() });
    STATES.lock().push(State {
        pid,
        parent: 0,
        group: pid,
        terminal: pid,
        session: pid,
        pty: None,
        cwd: String::from(cwd),
        root,
        fs: pid,
        cage: cage::Cage::default(),
        ids: Ids::of(cred.uid, cred.gid),
        line: Arc::from(words.iter().flat_map(|a| [a.as_bytes(), b"\0"].concat()).collect::<Vec<u8>>()),
        exe,
        brk_start: program.brk,
        brk: program.brk,
        fds: alloc::vec![terminal(), terminal(), terminal()],
        umask: 0o022,
        actions: alloc::vec![Action::default(); 65],
        threads: alloc::vec![Thread { id: pid, ..Thread::default() }],
        pending: 0,
        killed: None,
        alarm: (0, 0),
        senders: alloc::vec![Sender::default(); 65],
        limits: more::default_limits(),
        borrowed: false,
        children_time: 0,
        time: 0,
        death_signal: 0,
        ended: None,
    });
    Ok((program.space, program.start, program.stack))
}

// ---------- ช่วยอ่าน/เขียนหน่วยความจำของโปรแกรม ----------

// ข้อความแบบ C (จบด้วย \0) อ่านทีละหน้า ไม่แตะหน้าที่เกินจำเป็น
fn text_at(address: u64) -> Result<String, i64> {
    let mut out = Vec::new();
    let mut at = address;
    while out.len() < 4096 {
        let n = PAGE - at % PAGE;
        let part = user_slice(at, n).ok_or(-EFAULT)?;
        match part.iter().position(|&b| b == 0) {
            Some(end) => {
                out.extend_from_slice(&part[..end]);
                return String::from_utf8(out).map_err(|_| -EINVAL);
            }
            None => out.extend_from_slice(&part),
        }
        at += n;
    }
    Err(-36) // ENAMETOOLONG
}

fn put(address: u64, bytes: &[u8]) -> i64 {
    match user_room(address, bytes.len() as u64) {
        Some(mut out) => {
            out.copy_from_slice(bytes);
            0
        }
        None => -EFAULT,
    }
}

fn words(values: &[u64]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}

const AT_FDCWD: i32 = -100;

// path ตามกติกา ...at(): เริ่มที่ / = จากราก ไม่งั้นนับจากโฟลเดอร์ของ fd หรือโฟลเดอร์ปัจจุบัน
fn path_at(folder: u64, address: u64) -> Result<String, i64> {
    path_of(folder, &text_at(address)?)
}

fn path_of(folder: u64, name: &str) -> Result<String, i64> {
    if name.is_empty() {
        return Err(-ENOENT);
    }
    let from = if name.starts_with('/') || folder as i32 == AT_FDCWD { None } else {
        match object(folder as u32 as u64) {
            Some(Object::Folder { path, .. }) => Some(path),
            Some(_) => return Err(-ENOTDIR),
            None => return Err(-EBADF),
        }
    };
    let (root, cwd) = state(|s| (s.root.clone(), if from.is_none() { s.cwd.clone() } else { String::new() }));
    if &*root == cage::VOID {
        // รากว่าง: ไม่มีอะไรเลยนอกจากรากเอง และสิ่งที่อยู่ใต้โฟลเดอร์ที่เปิดค้างไว้ก่อนเข้ากรง (ปีนขึ้นไปไม่ได้)
        let Some(from) = from else {
            return if fs::resolve("", name).is_empty() { Ok(String::from(cage::VOID)) } else { Err(-ENOENT) };
        };
        let path = fs::resolve(&from, name);
        if path != from && !path.starts_with(&format!("{}/", from)) {
            return Err(-ENOENT);
        }
        return Ok(proc::through(&path).unwrap_or(path));
    }
    let path = fs::resolve(seen(&root, &from.unwrap_or(cwd)), name);
    // /dev/shm (หน่วยความจำร่วมแบบ POSIX: shm_open, sem_open) = โฟลเดอร์ธรรมดาที่ทุกคนใช้ได้ แล้ว mmap แบบ MAP_SHARED
    match path.strip_prefix("dev/shm") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            if !FS.lock().exists(SHM) {
                let _root = tasks::AsUser::root();
                let mut fs = FS.lock();
                let _ = fs.mkdir(SHM).and_then(|_| fs.chmod(SHM, 0o1777));
            }
            return Ok(format!("{}{}", SHM, rest));
        }
        _ => {}
    }
    if path.starts_with("proc/") || path.starts_with("dev/fd") {
        return Ok(proc::through(&path).unwrap_or(path));
    }
    Ok(rooted(&root, &path))
}

// path ที่โปรแกรมเห็น (ไม่มี / นำหน้า) → path จริง
fn rooted(root: &str, path: &str) -> String {
    match path {
        path if root.is_empty() || root != cage::VOID && fs::is_shared(path) => String::from(path),
        "" => String::from(root),
        path => format!("{}/{}", root, path),
    }
}

// กลับกัน: path จริง → ที่โปรแกรมเห็น
fn seen<'a>(root: &str, path: &'a str) -> &'a str {
    if root.is_empty() {
        return path;
    }
    match path.strip_prefix(root) {
        Some("") => "",
        Some(rest) if rest.starts_with('/') => &rest[1..],
        _ => path,
    }
}

// ก่อนอ่าน/รัน/ถามข้อมูล: ชื่อที่ไม่มีไฟล์จริงตรงนั้น แต่เรารู้ว่าหมายถึงอะไร
fn settle(path: String) -> String {
    if let Some(real) = command_file(&path) {
        return real;
    }
    // ห้องแยกที่ยังไม่มีไฟล์ตั้งค่าเน็ต: ใช้ที่เคอร์เนลแต่งให้
    if path.ends_with("/etc/resolv.conf") || path.ends_with("/etc/hosts") {
        let root = state(|s| s.root.clone());
        let short = seen(&root, &path);
        if short.len() < path.len() && matches!(short, "etc/resolv.conf" | "etc/hosts") && !FS.lock().exists(&path) {
            return String::from(short);
        }
    }
    // ทางลัดบนดิสก์ที่ชี้ไปของที่แต่งขึ้น เช่น /etc/mtab → /proc/self/mounts
    let real = FS.lock().real(&path, true).into_owned();
    if real != path && proc::node(&real).is_some() { real } else { path }
}

const SHM: &str = "tmp/.shm";

const HERE: u64 = AT_FDCWD as u32 as u64;

fn simple(result: Result<(), FsError>) -> i64 {
    result.map_or_else(errno, |_| 0)
}

// ---------- ไฟล์ ----------

fn open(folder: u64, name: u64, flags: u64, mode: u64) -> i64 {
    let path = match path_at(folder, name) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let mut path = if flags & 0x43 == 0 { settle(path) } else { path };
    let access = flags & 3;
    let (readable, writable) = (access != 1, access == 1 || access == 2);
    let mut text = None;
    let mut made_up = false; // โฟลเดอร์ที่แต่งขึ้น (/proc, /dev)
    for _ in 0..8 {
        match proc::node(&path) {
            None => break,
            Some(Node::Link(..)) if flags & 0x20000 != 0 && flags & 0x20_0000 == 0 => return errno(FsError::Loop),
            Some(Node::Link(_, Some(next))) => {
                path = next;
                continue;
            }
            Some(Node::Link(_, None)) => return -ENOENT,
            Some(Node::Opened(object)) => match object {
                Object::Folder { path: p, .. } => {
                    path = p;
                    continue;
                }
                Object::Pty(p, false) => return pty::open(p, flags),
                Object::File(f) => return reopen(&f, flags),
                Object::Socket(_) | Object::Unix(_) => return -ENXIO,
                object => return add_fd(object, flags, 0),
            },
            Some(Node::Thing(_)) if flags & 0x10000 != 0 => return -ENOTDIR,
            Some(Node::Thing(_)) if path == "dev/ptmx" => return pty::create(flags),
            Some(Node::Thing(Object::Pty(p, _))) => return pty::open(p, flags),
            Some(Node::Thing(Object::Terminal(0))) => return -ENXIO, // ไม่มีเทอร์มินัลประจำ
            Some(Node::Thing(object)) => return add_fd(object, flags, 0),
            Some(Node::Folder(_)) => made_up = true,
            Some(Node::Text(_)) if writable && proc::own_map(&path).is_some() => return add_fd(Object::Map(proc::own_map(&path).unwrap_or(0)), flags, 0),
            // เขียนได้แค่ค่าที่เราไม่ได้ใช้ (บอกตรง ๆ ว่าไม่ได้สำหรับที่เหลือ)
            Some(Node::Text(_)) if writable => return if path.ends_with("/oom_score_adj") || path.ends_with("/comm") { add_fd(Object::Null, flags, 0) } else { -EACCES },
            Some(Node::Text(t)) => text = Some(t),
        }
        break;
    }
    let (create, only_new, truncate) = (flags & 0x40 != 0, flags & 0x80 != 0, flags & 0x200 != 0);
    let (is_dir, exists) = {
        let fs = FS.lock();
        if flags & 0x20000 != 0 && fs.lstat(&path).is_ok_and(|e| e.link.is_some()) {
            return errno(FsError::Loop); // O_NOFOLLOW
        }
        if create && only_new && fs.exists(&path) {
            return -EEXIST;
        }
        (path.is_empty() || made_up || fs.is_dir(&path), text.is_some() || fs.exists(&fs.real(&path, true)))
    };
    if is_dir {
        if writable || create {
            return -EISDIR;
        }
        let allowed = if made_up { Ok(()) } else { FS.lock().check(&path, fs::R) };
        if let Err(e) = allowed {
            return errno(e);
        }
        return add_fd(Object::Folder { path, at: Arc::default() }, flags, 0);
    }
    // ไม่เจอเพราะไม่มี หรือเพราะอยู่ในโฟลเดอร์ที่เราเข้าไม่ได้: คนละคำตอบ (apt ใช้แยกว่าต้องอ่านไฟล์ .deb ในนาม root ไหม)
    let missing = || {
        let seen = FS.lock().stat(&path);
        seen.err().map_or(-ENOENT, errno)
    };
    if flags & 0x10000 != 0 {
        return if exists { -ENOTDIR } else { missing() }; // O_DIRECTORY
    }
    // ท่อมีชื่อ / socket / device บนดิสก์
    let special = if exists && text.is_none() { FS.lock().stat(&path).ok().filter(|e| e.special != 0) } else { None };
    if let Some(e) = special {
        let want = if readable { fs::R } else { 0 } | if writable { fs::W } else { 0 };
        let allowed = FS.lock().check(&path, want);
        return match (allowed, e.special) {
            (Err(e), _) => errno(e),
            (_, FIFO_FILE) => more::open_fifo(e.id, flags),
            _ => -ENXIO,
        };
    }
    if text.is_some() {
    } else if !exists {
        if !create {
            return missing();
        }
        if let Err(e) = fs::write_any(&path, &[]) {
            return errno(e);
        }
        let mode = mode as u16 & 0o777 & !state(|s| s.umask);
        let _ = FS.lock().chmod(&path, mode); // บน FAT ไม่มีสิทธิ์ไฟล์: ไม่เป็นไร
    } else {
        if writable {
            if let Err(e) = FS.lock().check(&path, fs::W) {
                return errno(e);
            }
            if fs::is_running(&path) {
                return errno(FsError::Busy);
            }
        }
        if truncate && writable {
            if let Err(e) = fs::write_any(&path, &[]) {
                return errno(e);
            }
        }
        if readable {
            if let Err(e) = FS.lock().check(&path, fs::R) {
                return errno(e);
            }
        }
    }
    let handle = match text {
        Some(text) => fs::Handle::text(text.into_bytes()),
        None => match fs::open_handle(&path) {
            Ok(h) => h,
            Err(e) => return errno(e),
        },
    };
    let file = File { path, handle: Arc::new(handle), pos: 0, readable, writable, append: flags & 0x400 != 0, seals: None };
    add_fd(Object::File(Arc::new(SpinLock::new(file))), flags, 0)
}

// เปิดซ้ำจาก /proc/self/fd/N: ไฟล์เดิม ตำแหน่งใหม่ (ใช้ได้แม้ไฟล์ไม่มีชื่อแล้ว เช่น memfd)
fn reopen(old: &Arc<SpinLock<File>>, flags: u64) -> i64 {
    let (path, handle, seals) = { let f = old.lock(); (f.path.clone(), f.handle.clone(), f.seals.clone()) };
    let (readable, writable) = (flags & 3 != 1, flags & 3 != 0);
    let cred = tasks::cred();
    let allowed = match handle.stat() {
        Some(e) => {
            let want = if readable { fs::R } else { 0 } | if writable { fs::W } else { 0 };
            e.meta.allows(&cred, want)
        }
        None => { let f = old.lock(); (f.readable || !readable) && (f.writable || !writable) }
    };
    if !allowed {
        return -EACCES;
    }
    if flags & 0x200 != 0 && writable {
        if seals.as_ref().is_some_and(|s| s.load(Ordering::SeqCst) & (more::SEAL_SHRINK | more::SEAL_WRITE) != 0) {
            return -EPERM;
        }
        if let Err(e) = handle.set_len(0) {
            return errno(e);
        }
    }
    let file = File { path, handle, pos: 0, readable, writable, append: flags & 0x400 != 0, seals };
    add_fd(Object::File(Arc::new(SpinLock::new(file))), flags, 0)
}

fn stopped() -> ! {
    tasks::end(Exit::Stopped, Some(String::from("stopped")))
}

fn is_nonblocking(fd: u64) -> bool {
    state(|s| s.fds.get(fd as usize).and_then(|f| f.as_ref()).is_some_and(|f| f.flags.load(Ordering::Relaxed) & 0x800 != 0))
}

// at = None: อ่านต่อจากตำแหน่งปัจจุบัน, Some = อ่านที่ตำแหน่งนั้นโดยไม่ขยับ (pread)
fn read(fd: u64, address: u64, length: u64, at: Option<u64>) -> i64 {
    let Some(object) = object(fd) else { return -EBADF };
    let length = length.min(16 << 20); // อ่านได้น้อยกว่าที่ขอเป็นเรื่องปกติของ Unix
    let Some(mut out) = user_room(address, length) else { return -EFAULT };
    if out.is_empty() {
        return 0;
    }
    read_bytes(fd, object, &mut out, at)
}

fn read_bytes(fd: u64, object: Object, out: &mut [u8], at: Option<u64>) -> i64 {
    let number = |out: &mut [u8], value: Result<u64, i64>| match value {
        _ if out.len() < 8 => -EINVAL,
        Ok(v) => {
            out[..8].copy_from_slice(&v.to_le_bytes());
            8
        }
        Err(e) => e,
    };
    match object {
        Object::Socket(s) => match socket::receive_bytes(fd, &s, out.len(), 0) {
            Ok((data, n, _)) => {
                out[..data.len()].copy_from_slice(&data);
                n
            }
            Err(e) => e,
        },
        Object::Unix(s) => match s.receive(fd, out.len(), 0) {
            Ok(got) => {
                out[..got.data.len()].copy_from_slice(&got.data);
                close_all(got.fds.into_iter().map(Some).collect()); // read ธรรมดารับ fd ไม่ได้: ที่แนบมาหาย
                got.data.len() as i64
            }
            Err(e) => e,
        },
        Object::Event(_) | Object::Timer(_) if out.len() < 8 => -EINVAL,
        Object::Event(e) => number(out, socket::event_read(fd, &e)),
        Object::Timer(t) => number(out, more::read_timer(fd, &t, is_nonblocking(fd))),
        Object::Signals(set) => more::read_signals(set.load(Ordering::SeqCst), out, is_nonblocking(fd)),
        Object::Epoll(_) | Object::Process(_) => -EINVAL,
        Object::Pty(p, master) => p.read(fd, master, out),
        Object::Terminal(id) => {
            let nonblocking = is_nonblocking(fd);
            loop {
                let seen = tasks::event_count();
                if terminal(id, |_| ()).is_none() {
                    return 0; // หน้าต่างปิดไปแล้ว
                }
                let flags = line_flags(id);
                let got = if flags & 2 != 0 { process::try_line(id, out, flags & 8 != 0) } else { process::try_keys(id, out) };
                if let Some(n) = got {
                    return n;
                }
                if nonblocking {
                    return -EAGAIN;
                }
                if let Err(e) = wait(seen, u64::MAX) {
                    return e;
                }
            }
        }
        Object::File(file) => {
            let mut f = file.lock();
            if !f.readable {
                return -EBADF;
            }
            if let Some(at) = at {
                // pread: ไม่ใช้ตำแหน่งร่วม หลาย thread อ่านพร้อมกันได้
                let handle = f.handle.clone();
                drop(f);
                return handle.read(at as usize, out).map_or_else(errno, |n| n as i64);
            }
            match f.handle.read(f.pos, out) {
                Ok(n) => {
                    f.pos += n;
                    n as i64
                }
                Err(e) => errno(e),
            }
        }
        Object::Folder { .. } => -EISDIR,
        Object::Null => 0,
        Object::Map(_) | Object::Sound(_) | Object::SoundCard => -EINVAL,
        Object::Zero | Object::Full => {
            out.fill(0);
            out.len() as i64
        }
        Object::Random => {
            crate::random::fill(out);
            out.len() as i64
        }
        Object::PipeRead(pipe) | Object::PipeBoth(pipe) => {
            let nonblocking = is_nonblocking(fd);
            loop {
                let seen = tasks::event_count();
                {
                    let mut data = pipe.data.lock();
                    if !data.is_empty() {
                        let n = data.len().min(out.len());
                        // ของในวงกลมอาจพับเป็นสองท่อน
                        let (one, two) = data.as_slices();
                        let k = one.len().min(n);
                        out[..k].copy_from_slice(&one[..k]);
                        out[k..n].copy_from_slice(&two[..n - k]);
                        data.drain(..n);
                        drop(data);
                        pipe.drained(); // มีที่ว่างให้คนเขียนแล้ว
                        return n as i64;
                    }
                }
                sweep();
                if pipe.writers.load(Ordering::SeqCst) == 0 {
                    if !pipe.data.lock().is_empty() {
                        continue; // เขียนแล้วปิดทันทีระหว่างที่เราดูอยู่
                    }
                    return 0; // ไม่มีใครเขียนแล้ว = จบ
                }
                if nonblocking {
                    return -EAGAIN; // O_NONBLOCK
                }
                if let Err(e) = wait_on(seen, u64::MAX, pipe.came()) {
                    return e;
                }
            }
        }
        Object::PipeWrite(..) => -EBADF,
    }
}

const PIPE_ROOM: usize = 65536;

fn write(fd: u64, address: u64, length: u64, at: Option<u64>) -> i64 {
    let Some(object) = object(fd) else { return -EBADF };
    let Some(bytes) = user_slice(address, length.min(16 << 20)) else { return -EFAULT };
    write_bytes(fd, &object, &bytes, at)
}

fn write_bytes(fd: u64, object: &Object, bytes: &[u8], at: Option<u64>) -> i64 {
    match object {
        Object::Terminal(id) => {
            if terminal(*id, |_| ()).is_none() {
                return if state(|s| s.session == *id) { bytes.len() as i64 } else { -5 }; // -5 = EIO
            }
            // OPOST + ONLCR: โปรแกรมทั่วไปพิมพ์แค่ \n เคอร์เนลเติม "กลับต้นบรรทัด" ให้ โปรแกรมเต็มจอปิดไว้แล้วสั่งเอง
            let settings = terminal(*id, |t| u32_at(&t.settings, 4).unwrap_or(5)).unwrap_or(5);
            if settings & 5 == 5 && bytes.contains(&b'\n') {
                let mut out = Vec::with_capacity(bytes.len() + 64);
                for &b in bytes {
                    if b == b'\n' {
                        out.push(b'\r');
                    }
                    out.push(b);
                }
                process::print(*id, &out);
            } else {
                process::print(*id, bytes);
            }
            bytes.len() as i64
        }
        Object::File(file) => {
            let mut f = file.lock();
            if !f.writable {
                return -EBADF;
            }
            let from = if f.append { None } else { Some(at.map_or(f.pos, |a| a as usize)) };
            if let Some(seals) = f.sealed().filter(|&s| s != 0) {
                let end = from.unwrap_or(f.handle.len()) + bytes.len();
                if seals & (more::SEAL_WRITE | more::SEAL_FUTURE) != 0 || seals & more::SEAL_GROW != 0 && end > f.handle.len() {
                    return -EPERM;
                }
            }
            if at.is_some() {
                let handle = f.handle.clone();
                drop(f);
                return handle.write(from, bytes).map_or_else(errno, |(n, _)| n as i64);
            }
            match f.handle.write(from, bytes) {
                Ok((n, end)) => {
                    f.pos = end;
                    n as i64
                }
                Err(e) => errno(e),
            }
        }
        Object::Null | Object::Zero | Object::Random => bytes.len() as i64,
        Object::Map(which) => cage::write_map(*which, bytes),
        Object::Sound(_) | Object::SoundCard => -EINVAL,
        Object::Full => -28, // ENOSPC
        Object::Socket(s) => {
            let data = bytes[..bytes.len().min(1 << 20)].to_vec();
            socket::send_bytes(fd, s, &data, 0, None)
        }
        Object::Unix(s) => s.send(fd, bytes, Vec::new(), 0, None, unix::Who::me()),
        Object::Event(e) => {
            let Some(v) = u64_at(bytes, 0) else { return -EINVAL };
            {
                let mut e = e.lock();
                e.0 = e.0.saturating_add(v).min(u64::MAX - 1);
                e.2 = e.2.wrapping_add(1);
            }
            tasks::ring(tasks::bell(Arc::as_ptr(e), 0));
            8
        }
        Object::Epoll(_) | Object::Timer(_) | Object::Signals(_) | Object::Process(_) => -EINVAL,
        Object::Pty(p, master) => p.write(fd, *master, bytes),
        Object::PipeWrite(pipe) | Object::PipeBoth(pipe) => {
            let nonblocking = is_nonblocking(fd);
            // ก้อนไม่เกิน 4096 ไบต์ต้องลงทีเดียวทั้งก้อน (สัญญาของ Unix): หลายโปรแกรมเขียนท่อเดียวกันแล้วบรรทัดไม่ปนกัน
            let least = if bytes.len() <= 4096 { bytes.len() } else { 1 };
            let mut sent = 0;
            loop {
                let seen = tasks::event_count();
                sweep();
                if pipe.readers.load(Ordering::SeqCst) == 0 {
                    kill(tasks::current_process() as i32, 13); // SIGPIPE: ไม่มีใครฟังแล้ว ("yes | head" จบได้เพราะตัวนี้)
                    return -EPIPE;
                }
                let n = {
                    let mut data = pipe.data.lock();
                    let room = PIPE_ROOM.saturating_sub(data.len());
                    let n = if room < least { 0 } else { room.min(bytes.len() - sent) };
                    data.extend(&bytes[sent..sent + n]);
                    if sent + n < bytes.len() {
                        pipe.crowded.store(true, Ordering::SeqCst); // ยังถือกุญแจของท่ออยู่: คนอ่านรอบหน้าเห็นแน่
                    }
                    n
                };
                sent += n;
                if n > 0 {
                    pipe.arrived.fetch_add(1, Ordering::Relaxed);
                    tasks::ring(pipe.came());
                }
                if sent == bytes.len() || nonblocking && sent > 0 {
                    return sent as i64;
                }
                pipe.full.fetch_add(1, Ordering::Relaxed);
                if nonblocking {
                    return -EAGAIN;
                }
                if let Err(e) = wait_on(seen, u64::MAX, pipe.room()) {
                    return if sent > 0 { sent as i64 } else { e };
                }
            }
        }
        Object::Folder { .. } | Object::PipeRead(..) => -EBADF,
    }
}

// readv/writev: ตารางของ (ที่อยู่, ความยาว) หลายก้อนในคำสั่งเดียว
fn vector(fd: u64, table: u64, count: u64, at: Option<u64>, writing: bool) -> i64 {
    if count > 1024 {
        return -EINVAL;
    }
    let Some(raw) = user_slice(table, count * 16) else { return -EFAULT };
    let raw = raw.to_vec();
    // ที่ไม่ใช่ไฟล์: ทั้งตารางเป็นการอ่าน/เขียนครั้งเดียว (ก้อน UDP ต้องไม่ถูกแบ่ง และต้องไม่ไปรอก้อนที่สองเมื่อได้ของแล้ว)
    let Some(object) = object(fd) else { return -EBADF };
    if !matches!(object, Object::File(_) | Object::Terminal(_)) {
        let parts: Vec<(u64, u64)> = raw.chunks_exact(16).map(|p| (u64_at(p, 0).unwrap_or(0), u64_at(p, 8).unwrap_or(0))).collect();
        return if writing { gather(&parts).map_or_else(|e| e, |data| write_bytes(fd, &object, &data, at)) } else {
            let room = parts.iter().fold(0u64, |t, p| t.saturating_add(p.1)).min(1 << 20) as usize;
            if room == 0 {
                return 0;
            }
            let mut data = alloc::vec![0u8; room];
            let n = read_bytes(fd, object, &mut data, at);
            if n > 0 && !scatter(&parts, &data[..n as usize]) { -EFAULT } else { n }
        };
    }
    let mut total = 0;
    for part in raw.chunks_exact(16) {
        let (address, length) = (u64_at(part, 0).unwrap_or(0), u64_at(part, 8).unwrap_or(0));
        if length == 0 {
            continue;
        }
        let at = at.map(|at| at + total as u64);
        let n = if writing { write(fd, address, length, at) } else { read(fd, address, length, at) };
        if n < 0 {
            return if total > 0 { total } else { n };
        }
        total += n;
        if (n as u64) < length {
            break;
        }
    }
    total
}

// รวมหลายก้อนของโปรแกรมเป็นก้อนเดียว (ไม่เกิน 1 MB) / แจกก้อนเดียวลงหลายที่
fn gather(parts: &[(u64, u64)]) -> Result<Vec<u8>, i64> {
    let mut data = Vec::new();
    for &(at, n) in parts {
        let n = n.min((1 << 20) - data.len() as u64);
        data.extend_from_slice(&user_slice(at, n).ok_or(-EFAULT)?);
    }
    Ok(data)
}

fn scatter(parts: &[(u64, u64)], mut data: &[u8]) -> bool {
    for &(at, room) in parts {
        let k = data.len().min(room as usize);
        if k > 0 && put(at, &data[..k]) < 0 {
            return false;
        }
        data = &data[k..];
    }
    true
}

fn seek(fd: u64, offset: i64, whence: u64) -> i64 {
    match object(fd) {
        Some(Object::File(file)) => {
            let mut f = file.lock();
            let base = match whence {
                0 => 0,
                1 => f.pos as i64,
                2 => f.handle.len() as i64,
                _ => return -EINVAL,
            };
            match base.checked_add(offset).filter(|&n| n >= 0) {
                Some(new) => {
                    f.pos = new as usize;
                    new
                }
                None => -EINVAL,
            }
        }
        Some(Object::Folder { at, .. }) if whence == 0 => {
            at.lock().at = offset.max(0) as usize;
            offset.max(0)
        }
        Some(Object::Null | Object::Zero | Object::Full) => 0,
        Some(_) => -ESPIPE,
        None => -EBADF,
    }
}

// ---------- ข้อมูลไฟล์ (stat) ----------

struct Stat {
    mode: u32,
    size: u64,
    uid: u32,
    gid: u32,
    inode: u64,
    links: u32,
    room: u64,
    times: [u32; 3], // atime, mtime, ctime
    device: u64,     // ไฟล์อุปกรณ์: เป็นอุปกรณ์อะไร
}

// เลขประจำไฟล์ของสิ่งที่ไม่ได้อยู่ในระบบไฟล์ (/dev, /proc, ดิสก์ FAT): คำนวณจากชื่อ (ชื่อเดียวกันได้เลขเดิมเสมอ)
fn inode(path: &str) -> u64 {
    path.bytes().fold(0xcbf2_9ce4_8422_2325, |h: u64, b| (h ^ b as u64).wrapping_mul(0x0100_0000_01b3)) >> 16 | 1
}

// follow = เจอทางลัด (symlink) ให้ดูของที่ปลายทาง ไม่ใช่ตัวทางลัด
fn stat_path(path: &str, follow: bool) -> Result<Stat, i64> {
    let path = &*if follow { settle(String::from(path)) } else { command_file(path).unwrap_or_else(|| String::from(path)) };
    let now = crate::tls::unix_now() as u32;
    let (uid, gid) = if path.starts_with("proc/") { proc::owner_of(path) } else { (0, 0) };
    let other = |mode, size| Ok(Stat { mode, size, uid, gid, inode: inode(path), links: 1, room: size, times: [now; 3], device: 0 });
    if path == cage::VOID {
        return other(0o040555, 0);
    }
    match proc::node(path) {
        None => {}
        Some(Node::Text(text)) => return other(0o100444, text.len() as u64),
        // จำนวนลิงก์ของโฟลเดอร์ = 2 + โฟลเดอร์ย่อย: Chromium นับ thread ของตัวเองจาก /proc/self/task แบบนี้
        Some(Node::Folder(list)) => return other(0o040755, 4096).map(|s| Stat { links: 2 + list.iter().filter(|(_, kind)| *kind == proc::FOLDER).count() as u32, ..s }),
        Some(Node::Thing(o @ (Object::Pty(..) | Object::Terminal(1..)))) if path != "dev/tty" => return stat_object(o),
        Some(Node::Thing(o)) => return other(0o020666, 0).map(|s| Stat { device: proc::device_number(&o, path), ..s }),
        Some(Node::Link(text, to)) => return match to {
            Some(to) if follow => stat_path(&to, true),
            _ if follow => Err(-ENOENT),
            _ => other(0o120777, text.len() as u64),
        },
        Some(Node::Opened(o)) => return if follow { stat_object(o) } else { other(0o120700, 64) },
    }
    let e = if follow { FS.lock().stat(path) } else { FS.lock().lstat(path) }.map_err(errno)?;
    Ok(stat_of(path, &e))
}

fn stat_of(path: &str, e: &fs::Entry) -> Stat {
    let (kind, size) = match &e.link {
        Some(target) => (0o120000, target.len() as u64),
        None if e.is_dir => (0o040000, 4096),
        None if e.special != 0 => (e.special as u32, 0),
        None => (0o100000, e.size as u64),
    };
    let inode = if e.id == 0 { inode(path) } else { e.id };
    Stat { mode: kind | e.meta.mode as u32, size, uid: e.meta.uid, gid: e.meta.gid, inode, links: e.links, room: e.room, times: [e.atime, e.mtime, e.ctime], device: 0 }
}

fn stat_fd(fd: u64) -> Result<Stat, i64> {
    stat_object(object(fd).ok_or(-EBADF)?)
}

fn stat_object(object: Object) -> Result<Stat, i64> {
    let own = |mode, size, path: &str| Stat { mode, size, uid: tasks::cred().uid, gid: tasks::cred().gid, inode: inode(path), links: 1, room: size, times: [crate::tls::unix_now() as u32; 3], device: 0 };
    let device = proc::device_number(&object, "");
    Ok(match object {
        Object::File(file) => {
            let (path, handle) = {
                let f = file.lock();
                (f.path.clone(), f.handle.clone())
            };
            let size = handle.len() as u64;
            if let Some(e) = handle.stat() {
                return Ok(stat_of(&path, &e)); // แม้ชื่อเปลี่ยนหรือถูกลบไปแล้ว
            }
            let mut s = Some(&path).filter(|p| !p.is_empty()).and_then(|p| stat_path(p, true).ok()).unwrap_or(Stat { links: 0, ..own(0o100600, size, "deleted") });
            s.size = size;
            s
        }
        Object::Folder { path, .. } => stat_path(&path, true)?,
        Object::Terminal(_) => Stat { device, ..own(0o020620, 0, &proc::describe(&object)[1..]) },
        Object::Pty(p, master) => {
            let ((uid, gid), device) = p.about();
            if master { Stat { device: 0x502, ..own(0o020666, 0, "dev/ptmx") } } else { Stat { uid, gid, device, ..own(0o020620, 0, &format!("dev/pts/{}", p.number)) } }
        }
        Object::Null | Object::Zero | Object::Random | Object::Full => Stat { device, uid: 0, gid: 0, ..own(0o020666, 0, "dev/null") },
        // เลขประจำตัวต่างกันทุกท่อ/socket: โปรแกรมใช้ดูว่า fd สองตัวเป็นของชิ้นเดียวกันไหม
        Object::PipeRead(p) | Object::PipeWrite(p) | Object::PipeBoth(p) => Stat { inode: Arc::as_ptr(&p) as u64 >> 4, ..own(0o010600, 0, "") },
        Object::Socket(s) => Stat { inode: Arc::as_ptr(&s) as u64 >> 4, ..own(0o140777, 0, "") },
        Object::Unix(s) => Stat { inode: Arc::as_ptr(&s) as u64 >> 4, ..own(0o140777, 0, "") },
        Object::Map(_) => own(0o100644, 0, "proc/self/uid_map"),
        Object::Sound(_) | Object::SoundCard => Stat { device, uid: 0, gid: 0, ..own(0o020666, 0, "dev/snd") },
        Object::Event(_) | Object::Epoll(_) | Object::Timer(_) | Object::Signals(_) | Object::Process(_) => own(0o600, 0, "anon"),
    })
}

fn put_stat(address: u64, s: Result<Stat, i64>) -> i64 {
    let s = match s {
        Ok(s) => s,
        Err(e) => return e,
    };
    let mut b = [0u8; 144];
    let mut set = |at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
    set(0, &1u64.to_le_bytes());
    set(8, &s.inode.to_le_bytes());
    set(16, &(s.links as u64).to_le_bytes());
    set(24, &s.mode.to_le_bytes());
    set(28, &s.uid.to_le_bytes());
    set(32, &s.gid.to_le_bytes());
    set(40, &s.device.to_le_bytes());
    set(48, &s.size.to_le_bytes());
    set(56, &4096u64.to_le_bytes());
    set(64, &s.room.div_ceil(512).to_le_bytes());
    for (i, t) in s.times.iter().enumerate() {
        set(72 + i * 16, &(*t as u64).to_le_bytes());
    }
    put(address, &b)
}

fn put_statx(address: u64, s: Result<Stat, i64>) -> i64 {
    let s = match s {
        Ok(s) => s,
        Err(e) => return e,
    };
    let mut b = [0u8; 256];
    let mut set = |at: usize, v: &[u8]| b[at..at + v.len()].copy_from_slice(v);
    set(0, &0x7FFu32.to_le_bytes()); // มีข้อมูลพื้นฐานครบ
    set(4, &4096u32.to_le_bytes());
    set(16, &s.links.to_le_bytes());
    set(20, &s.uid.to_le_bytes());
    set(24, &s.gid.to_le_bytes());
    set(28, &(s.mode as u16).to_le_bytes());
    set(32, &s.inode.to_le_bytes());
    set(40, &s.size.to_le_bytes());
    set(48, &s.room.div_ceil(512).to_le_bytes());
    let [a, m, c] = s.times;
    for (at, t) in [(64, a), (80, c), (96, c), (112, m)] {
        set(at, &(t as u64).to_le_bytes());
    }
    set(128, &((s.device >> 8) as u32).to_le_bytes());
    set(132, &((s.device & 0xFF) as u32).to_le_bytes());
    set(140, &1u32.to_le_bytes()); // เลขดิสก์ (ตรงกับ st_dev = 1 ใน put_stat)
    put(address, &b)
}

// newfstatat/statx: ชื่อว่าง + AT_EMPTY_PATH = ถามที่ fd เลย
fn stat_at(folder: u64, name: u64, flags: u64) -> Result<Stat, i64> {
    if flags & 0x1000 != 0 && text_at(name).is_ok_and(|t| t.is_empty()) {
        return if folder as i32 == AT_FDCWD { stat_path(&state(|s| s.cwd.clone()), true) } else { stat_fd(folder as u32 as u64) };
    }
    stat_path(&path_at(folder, name)?, flags & 0x100 == 0) // AT_SYMLINK_NOFOLLOW
}

fn list_folder(fd: u64, address: u64, room: u64) -> i64 {
    let Some(Object::Folder { path, at }) = object(fd) else { return -ENOTDIR };
    let mut list = at.lock();
    if list.at == 0 {
        let mut names = alloc::vec![(String::from("."), 4, 0), (String::from(".."), 4, 0)];
        if let Some(Node::Folder(list)) = proc::node(&path) {
            names.extend(list.into_iter().map(|(n, kind)| (n, kind, 0)));
        }
        names.extend(FS.lock().list_dir(&path).into_iter().map(|e| (e.name, if e.link.is_some() { 10 } else if e.is_dir { 4 } else if e.special != 0 { (e.special >> 12) as u8 } else { 8 }, e.id)));
        list.names = names;
    }
    let mut out = Vec::new();
    let mut i = list.at;
    while let Some((name, kind, id)) = list.names.get(i) {
        let size = (19 + name.len() + 1).div_ceil(8) * 8;
        if out.len() + size > room as usize {
            if out.is_empty() {
                return -EINVAL; // buffer เล็กกว่าหนึ่งรายการ
            }
            break;
        }
        let start = out.len();
        out.extend(if *id == 0 { inode(&fs::join(&path, name)) } else { *id }.to_le_bytes());
        out.extend((i as u64 + 1).to_le_bytes());
        out.extend((size as u16).to_le_bytes());
        out.push(*kind);
        out.extend(name.as_bytes());
        out.resize(start + size, 0);
        i += 1;
    }
    match put(address, &out) {
        0 => {
            list.at = i;
            out.len() as i64
        }
        e => e,
    }
}

fn access(folder: u64, name: u64, mode: u64) -> i64 {
    let path = match path_at(folder, name) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let path = settle(path);
    match proc::node(&path) {
        None => {}
        Some(Node::Text(_)) => return if mode & 3 != 0 { -EACCES } else { 0 },
        Some(Node::Link(_, None)) => return -ENOENT,
        Some(_) => return 0,
    }
    if path.is_empty() && mode & 2 == 0 {
        return 0;
    }
    let fs = FS.lock();
    if let Err(e) = fs.stat(&path) {
        return errno(e);
    }
    if mode & 7 == 0 { 0 } else { simple(fs.check(&path, mode as u16 & 7)) }
}

fn control(fd: u64, request: u64, argument: u64) -> i64 {
    match (object(fd), request) {
        (None, _) => -EBADF,
        (Some(Object::Pty(p, master)), _) if !matches!(request, 0x5421 | 0x5450 | 0x5451) => p.control(master, request, argument),
        (Some(Object::Sound(p)), _) if !matches!(request, 0x5421 | 0x5450 | 0x5451) => p.control(fd, request, argument),
        (Some(Object::SoundCard), _) if !matches!(request, 0x5421 | 0x5450 | 0x5451) => sound::card_control(request, argument),
        // FIONBIO: ไม่ต้องรอเวลาอ่าน/เขียน
        (Some(_), 0x5421) => match user_slice(argument, 4).and_then(|b| u32_at(&b, 0)) {
            Some(on) => {
                state(|s| s.fds[fd as usize].as_ref().map(|f| if on != 0 { f.flags.fetch_or(0x800, Ordering::Relaxed) } else { f.flags.fetch_and(!0x800, Ordering::Relaxed) }));
                0
            }
            None => -EFAULT,
        },
        // FIOCLEX / FIONCLEX
        (Some(_), 0x5451 | 0x5450) => {
            state(|s| s.fds[fd as usize].as_mut().map(|f| f.cloexec = request == 0x5451));
            0
        }
        // SIOCGIFINDEX / SIOCGIFNAME: ชื่อการ์ดแลน ↔ หมายเลข (lo = 1, eth0 = 2)
        (Some(Object::Socket(_) | Object::Unix(_)), 0x8933 | 0x8910) => {
            let Some(b) = user_slice(argument, 20) else { return -EFAULT };
            let name = b[..16].split(|c| *c == 0).next().unwrap_or(&[]);
            let index = u32_at(&b, 16).unwrap_or(0);
            match (request, name, index) {
                (0x8933, b"lo", _) => put(argument + 16, &1u32.to_le_bytes()),
                (0x8933, b"eth0", _) => put(argument + 16, &2u32.to_le_bytes()),
                (0x8910, _, 1) => put(argument, b"lo\0"),
                (0x8910, _, 2) => put(argument, b"eth0\0"),
                _ => -19, // ENODEV
            }
        }
        // FIONREAD: มีรออ่านกี่ไบต์
        (Some(Object::Socket(s)), 0x541B) => put(argument, &(s.waiting_bytes() as u32).to_le_bytes()),
        (Some(Object::Unix(s)), 0x541B) => put(argument, &(s.waiting_bytes() as u32).to_le_bytes()),
        (Some(Object::PipeRead(p) | Object::PipeBoth(p)), 0x541B) => {
            let n = p.data.lock().len() as u32;
            put(argument, &n.to_le_bytes())
        }
        (Some(Object::File(f)), 0x541B) => {
            let left = { let f = f.lock(); f.handle.len().saturating_sub(f.pos) };
            put(argument, &(left as u32).to_le_bytes())
        }
        // TCGETS: ถามว่าเป็น terminal ไหม (isatty) และตั้งค่าไว้อย่างไร
        (Some(Object::Terminal(id)), _) if terminal(id, |_| ()).is_none() => -5, // หน้าต่างปิดไปแล้ว (EIO)
        (Some(Object::Terminal(id)), 0x5401) => {
            let t = terminal(id, |t| t.settings).unwrap_or([0; 36]);
            put(argument, &t)
        }
        // TCGETS2 / TCSETS2: เหมือนกันแต่มีความเร็วสาย (ขาเข้า, ขาออก) ต่อท้าย
        (Some(Object::Terminal(id)), 0x802C_542A) => {
            let t = terminal(id, |t| t.settings).unwrap_or([0; 36]);
            put(argument, &[&t[..], &38400u32.to_le_bytes(), &38400u32.to_le_bytes()].concat())
        }
        (Some(Object::Terminal(_)), 0x402C_542B..=0x402C_542D) => control(fd, 0x5402, argument),
        // TCSETS: shell และ editor ปิด "รับทีละบรรทัด" เพื่อรับทุกแป้นเอง
        (Some(Object::Terminal(id)), 0x5402..=0x5404) => match user_slice(argument, 36) {
            Some(b) => {
                let b: [u8; 36] = (&*b).try_into().unwrap_or([0; 36]);
                terminal(id, |t| t.settings = b);
                0
            }
            None => -EFAULT,
        },
        (Some(Object::Terminal(_)), 0x540E) => 0, // ขอเป็นเจ้าของ terminal
        (Some(Object::Terminal(id)), 0x540F) => {
            let group = terminal(id, |t| t.foreground).unwrap_or(0);
            put(argument, &group.to_le_bytes())
        }
        (Some(Object::Terminal(id)), 0x5410) => match user_slice(argument, 4).and_then(|b| u32_at(&b, 0)) {
            Some(group) => {
                terminal(id, |t| t.foreground = group);
                0
            }
            None => -EFAULT,
        },
        (Some(Object::Terminal(id)), 0x5429) => put(argument, &id.to_le_bytes()),
        (Some(Object::Terminal(_)), 0x5409 | 0x540A | 0x540B | 0x540C | 0x540D | 0x5425) => 0, // รอส่งหมด, หยุด/เดินต่อ, ทิ้งที่ค้าง
        (Some(Object::Terminal(id)), 0x5413) => {
            let (rows, columns) = process::size(id);
            put(argument, &(rows as u64 | (columns as u64) << 16).to_le_bytes())
        }
        _ => -ENOTTY,
    }
}

fn file_control(fd: u64, command: u64, argument: u64) -> i64 {
    let Some(entry) = state(|s| s.fds.get(fd as usize).cloned().flatten()) else { return -EBADF };
    match command {
        0 | 1030 => {
            // F_DUPFD / F_DUPFD_CLOEXEC
            if argument as usize >= MAX_FDS {
                return -EINVAL;
            }
            install(Fd { cloexec: command == 1030, ..entry }, argument as usize)
        }
        1 => entry.cloexec as i64,
        2 => {
            state(|s| s.fds[fd as usize].as_mut().map(|f| f.cloexec = argument & 1 != 0));
            0
        }
        3 => (entry.flags.load(Ordering::Relaxed) & (3 | 0x400 | 0x800 | 0x20_0000)) as i64,
        4 => {
            let changing = 0x400 | 0x800; // O_APPEND, O_NONBLOCK (ที่เหลือเปลี่ยนทีหลังไม่ได้)
            let old = entry.flags.load(Ordering::Relaxed);
            entry.flags.store(old & !changing | argument as u32 & changing, Ordering::Relaxed);
            if let Object::File(file) = &entry.object.0 {
                file.lock().append = argument & 0x400 != 0;
            }
            0
        }
        5 | 6 | 7 | 36 | 37 | 38 => match &entry.object.0 {
            Object::File(file) => record_lock(file, command, argument),
            _ => -EINVAL,
        },
        8..=11 => 0, // ใครรับ SIGIO: เราไม่ส่ง
        1031 | 1032 => match &entry.object.0 {
            Object::PipeRead(_) | Object::PipeWrite(_) | Object::PipeBoth(_) => PIPE_ROOM as i64,
            _ => -EBADF,
        },
        1033 | 1034 => match &entry.object.0 {
            Object::File(file) => more::seals(file, (command == 1033).then_some(argument)),
            _ => -EINVAL,
        },
        _ => -EINVAL,
    }
}

fn duplicate(old: u64, new: u64, flags: u64) -> i64 {
    if new as usize >= MAX_FDS {
        return -EBADF;
    }
    let Some(entry) = state(|s| s.fds.get(old as usize).cloned().flatten()) else { return -EBADF };
    if old == new {
        return new as i64;
    }
    let entry = Fd { cloexec: flags & 0x80000 != 0, ..entry };
    let before = state(|s| {
        if s.fds.len() <= new as usize {
            s.fds.resize_with(new as usize + 1, || None);
        }
        s.fds[new as usize].replace(entry)
    });
    if let Some(f) = before {
        socket::forget(&f);
        unlock_closed(&f.object.0);
        close_fd(f);
    }
    new as i64
}

fn make_pipe(address: u64, flags: u64) -> i64 {
    let pipe = Arc::new(Pipe::default());
    // สองปลายต้องเกิดก่อนใส่ลงตาราง: ไม่มีจังหวะที่ใครเห็นว่าอีกฝั่งเป็น 0
    let ends = [Fd::new(Object::PipeRead(pipe.clone()), flags & 0x80800), Fd::new(Object::PipeWrite(pipe), flags & 0x80800 | 1)];
    let [r, w] = ends.map(|fd| install(fd, 0));
    if w < 0 {
        if let Some(fd) = state(|s| s.fds.get_mut(r.max(0) as usize).filter(|_| r >= 0).and_then(|f| f.take())) {
            close_fd(fd);
        }
        return -EMFILE;
    }
    put(address, &[(r as u32).to_le_bytes(), (w as u32).to_le_bytes()].concat())
}

fn terminal_ready(id: u32) -> bool {
    if line_flags(id) & 2 != 0 { process::has_line(id) } else { process::has_key(id) }
}

// ---------- หน่วยความจำ ----------

// จาก PROT_* ของ mmap/mprotect
fn rights(protection: u64) -> u8 {
    (if protection & 1 != 0 { READ } else { 0 }) | (if protection & 2 != 0 { WRITE } else { 0 }) | (if protection & 4 != 0 { EXEC } else { 0 })
}

fn map(hint: u64, length: u64, protection: u64, flags: u64, fd: u64, offset: u64) -> i64 {
    if length == 0 || length > USER_END - USER_BASE || offset % PAGE != 0 {
        return -EINVAL;
    }
    let length = page_up(length);
    let (fixed, anonymous, shared) = (flags & 0x10_0010 != 0, flags & 0x20 != 0, matches!(flags & 0x0F, 1 | 3));
    let allowed = rights(protection);
    let empty = || if shared { Kind::Shared { object: SharedMemory::new(), offset: 0 } } else { Kind::Memory };
    let kind = if anonymous {
        // ให้ RAM ตอนแตะ จึงจองเกินที่มีได้ (โปรแกรมส่วนใหญ่จองเผื่อ) แต่ก้อนเดียวใหญ่กว่า RAM + swap คือใช้จริงไม่ได้แน่
        if allowed & WRITE != 0 && flags & 0x4000 == 0 && length > (crate::heap::size() + crate::swap::usage().1 * 4096) as u64 {
            return -ENOMEM;
        }
        empty()
    } else {
        match object(fd) {
            Some(Object::File(file)) => {
                let f = file.lock();
                if !f.readable || shared && allowed & WRITE != 0 && !f.writable {
                    return -EACCES;
                }
                if shared && allowed & WRITE != 0 && f.sealed().is_some_and(|s| s & (more::SEAL_WRITE | more::SEAL_FUTURE) != 0) {
                    return -EPERM;
                }
                if shared && allowed & WRITE != 0 && !f.handle.can_share() {
                    return -ENODEV; // ไฟล์บนดิสก์ FAT: เขียนผ่านหน่วยความจำไม่ได้
                }
                Kind::File { handle: f.handle.clone(), offset, name: Arc::from(f.path.as_str()) }
            }
            Some(Object::Zero) => empty(),
            Some(Object::Sound(p)) => match p.ring(offset, length) {
                Ok(handle) => Kind::File { handle, offset: 0, name: Arc::from("dev/snd/pcmC0D0p") },
                Err(e) => return e,
            },
            Some(_) => return -ENODEV,
            None => return -EBADF,
        }
    };
    let Some(space) = tasks::current_space() else { return -ENOMEM };
    let place = space.with(|m| {
        let start = if fixed {
            if hint % PAGE != 0 || !in_user(hint, length) {
                return Err(-EINVAL);
            }
            if hint < USER_BASE && !m.has_low() {
                return Err(-ENOMEM); // ช่วงล่างมีเฉพาะโปรแกรมแบบที่อยู่ตายตัว
            }
            if flags & 0x10_0000 != 0 && m.regions.range(..hint + length).next_back().is_some_and(|(_, r)| r.end > hint) {
                return Err(-EEXIST); // MAP_FIXED_NOREPLACE
            }
            m.unmap(hint, hint + length); // ทับของเดิม
            hint
        } else {
            // ที่อยู่ที่โปรแกรมเสนอมา: ว่างก็ให้ตามนั้น (เครื่องยนต์ JavaScript อยากให้โค้ดที่สร้างเองอยู่ใกล้ตัวโปรแกรม)
            let wish = hint & !(PAGE - 1);
            if wish != 0 && in_user(wish, length) && (wish >= USER_BASE || m.has_low()) && m.is_free(wish, length) {
                wish
            } else {
                m.find_gap(length).ok_or(-ENOMEM)?
            }
        };
        m.insert(start, Region { end: start + length, allowed, kind, shared, stack: false });
        Ok(start)
    });
    match place {
        Ok(start) => {
            if flags & 0x8000 != 0 {
                let _ = vm::fault_in(start, length.min(64 << 20), allowed & WRITE != 0); // MAP_POPULATE
            }
            start as i64
        }
        Err(e) => e,
    }
}

// ช่วงที่โปรแกรมให้มา → (ต้น, ท้าย) ปัดเป็นหน้า
fn pages(start: u64, length: u64) -> Option<(u64, u64)> {
    let length = page_up(length);
    (start % PAGE == 0 && in_user(start, length)).then_some((start, start + length))
}

fn unmap(start: u64, length: u64) -> i64 {
    match (pages(start, length), tasks::current_space()) {
        (Some((a, b)), Some(space)) if b > a => {
            space.with(|m| m.unmap(a, b));
            0
        }
        _ => -EINVAL,
    }
}

fn protect(start: u64, length: u64, protection: u64) -> i64 {
    match (pages(start, length), tasks::current_space()) {
        (Some((a, b)), Some(space)) => if space.with(|m| m.protect(a, b, rights(protection))) { 0 } else { -ENOMEM },
        _ => -EINVAL,
    }
}

// ช่วงที่โปรแกรม "ถามถึง" (madvise, msync, mincore): ที่อยู่ไหนก็ถามได้ แม้ที่ที่ไม่มีวันเป็นของมัน เช่นหน้า 0
// คำตอบของ Linux คือ ENOMEM = ตรงนั้นว่าง (Claude Code ถามหน้า 0 แบบนี้ก่อนเริ่ม ตอบอย่างอื่น = มันไม่ยอมทำงาน)
fn asked(start: u64, length: u64) -> Option<(u64, u64)> {
    let end = start.checked_add(length)?.checked_add(PAGE - 1)? & !(PAGE - 1);
    (start % PAGE == 0).then_some((start, end))
}

fn advise(start: u64, length: u64, what: u64) -> i64 {
    let (Some((a, b)), Some(space)) = (asked(start, length), tasks::current_space()) else { return -EINVAL };
    // 18 = ล้างเป็นศูนย์ในโปรแกรมลูกหลัง fork: เรายังไม่ทำ ต้องบอกว่าไม่ทำ (ตัวสุ่มกุญแจของบางโปรแกรมเชื่อคำตอบนี้)
    if !matches!(what, 0..=4 | 8 | 10..=17 | 19..=23) {
        return -EINVAL;
    }
    if !space.with(|m| m.covers(a, b)) {
        // มีช่องว่าง: Linux ทำส่วนที่มีให้แล้วตอบ ENOMEM
        if matches!(what, 4 | 8) && in_user(a, b - a) {
            space.with(|m| m.forget(a, b));
        }
        return -ENOMEM;
    }
    match what {
        // 4 = ไม่ใช้แล้วทิ้งได้เลย, 8 = ทิ้งได้เมื่อ RAM ไม่พอ (เราทิ้งเลย ผลเหมือนกันตามสัญญา)
        4 | 8 => space.with(|m| m.forget(a, b)),
        22 | 23 => return if vm::fault_in(a, b - a, what == 23).is_ok() { 0 } else { -EFAULT }, // ขอ RAM เดี๋ยวนี้เลย
        _ => {} // แค่คำใบ้
    }
    0
}

// mremap: ขยาย/หด โดยไม่ก๊อปเนื้อ (realloc ก้อนใหญ่ของ C ใช้ตัวนี้)
fn remap(start: u64, old: u64, new: u64, flags: u64) -> i64 {
    let (Some((a, b)), Some(space)) = (pages(start, old), tasks::current_space()) else { return -EINVAL };
    let new = page_up(new);
    if new == 0 || new > USER_END - USER_BASE || flags & !1 != 0 || b == a {
        return -EINVAL;
    }
    space.with(|m| {
        let Some((from, region)) = m.region_at(a).map(|(s, r)| (s, r.clone())) else { return -EFAULT };
        if region.end < b {
            return -EFAULT;
        }
        if new <= b - a {
            m.unmap(a + new, b);
            return a as i64;
        }
        // ส่วนที่เพิ่ม: เหมือนช่วงเดิมต่อไปอีก
        let more = |at: u64| {
            let mut r = region.clone();
            if let Kind::File { offset, .. } | Kind::Shared { offset, .. } = &mut r.kind {
                *offset += b - from;
            }
            Region { end: at + new, ..r }
        };
        let room = m.regions.range(b..).next().map_or(USER_END, |(&s, r)| if r.stack { s.min(r.end - MOST_STACK) } else { s });
        if region.end == b && a + new <= room {
            m.insert(b, more(a));
            return a as i64;
        }
        if flags & 1 == 0 {
            return -ENOMEM;
        }
        let Some(to) = m.find_gap(new) else { return -ENOMEM };
        m.relocate(a, b - a, to);
        m.insert(to + (b - a), more(to));
        to as i64
    })
}

fn brk(address: u64) -> i64 {
    let (start, old) = state(|s| (s.brk_start, s.brk));
    let (from, to) = (page_up(old), page_up(address));
    let Some(space) = tasks::current_space() else { return old as i64 };
    if address < start || !in_user(address, PAGE) || address - start > crate::heap::size() as u64 {
        return old as i64;
    }
    let done = space.with(|m| {
        if to > from {
            if m.regions.range(..to + PAGE).next_back().is_some_and(|(_, r)| r.end > from) {
                return false;
            }
            m.insert(from, Region::memory(to, READ | WRITE));
        } else {
            m.unmap(to, from);
        }
        true
    });
    if !done {
        return old as i64;
    }
    state(|s| s.brk = address);
    address as i64
}

// ---------- เวลา ----------

fn clock(id: u64) -> Option<(u64, u64)> {
    const SECOND: u64 = 1_000_000_000;
    let now = crate::pic::nanoseconds();
    let split = |ns: u64| Some((ns / SECOND, ns % SECOND));
    match id {
        0 | 5 | 11 => {
            // เวลาจริง = เวลาตอนเปิดเครื่อง + uptime (คำนวณครั้งเดียว ไม่งั้นเวลากระโดดตอนนาฬิกาสองตัวไม่ตรงจังหวะ)
            static BOOT: SpinLock<u64> = SpinLock::new(0);
            let mut boot = BOOT.lock();
            if *boot == 0 {
                *boot = (crate::tls::unix_now() as u64).saturating_sub(now / SECOND);
            }
            split(*boot * SECOND + now)
        }
        1 | 4 | 6 | 7 => split(now),
        2 => split(tasks::cpu_time(tasks::current_process())), // เวลา CPU ของโปรแกรมนี้ / ของ thread นี้
        3 => split(tasks::thread_time()),
        _ => None,
    }
}

fn read_time(address: u64) -> Result<u64, i64> {
    let raw = user_slice(address, 16).ok_or(-EFAULT)?;
    let (s, n) = (u64_at(&raw, 0).unwrap_or(0), u64_at(&raw, 8).unwrap_or(0));
    if n >= 1_000_000_000 {
        return Err(-EINVAL);
    }
    Ok(s.saturating_mul(TIMER_HZ).saturating_add((n * TIMER_HZ).div_ceil(1_000_000_000)))
}

fn sleep(duration: u64) -> i64 {
    match read_time(duration) {
        Ok(t) => sleep_until(ticks().saturating_add(t).saturating_add(1)),
        Err(e) => e,
    }
}

fn sleep_until(until: u64) -> i64 {
    while ticks() < until {
        if let Err(e) = wait(tasks::event_count(), until) {
            return e;
        }
    }
    0
}

fn futex(address: u64, operation: u64, value: u64, timeout: u64, second: u64, third: u64) -> i64 {
    if address % 4 != 0 || user_slice(address, 4).is_none() {
        return -EFAULT;
    }
    let key = vm::futex_key(address, operation & 128 != 0);
    match operation & 0x7F {
        0 | 9 => {
            let until = match timeout {
                0 => u64::MAX,
                t => match read_time(t) {
                    Ok(d) if operation & 0x7F == 0 => ticks().saturating_add(d + 1),
                    Ok(d) => {
                        // แบบ bitset: เวลาเป็นจุดบนนาฬิกา ไม่ใช่ระยะ (บิต 256 = นาฬิกาเวลาจริง)
                        let now = clock(if operation & 256 != 0 { 0 } else { 1 }).map_or(0, |(s, n)| s * TIMER_HZ + n * TIMER_HZ / 1_000_000_000);
                        ticks().saturating_add(d.saturating_sub(now))
                    }
                    Err(e) => return e,
                },
            };
            loop {
                return match tasks::futex_wait(address, key, value as u32, until) {
                    tasks::FutexWait::Woken => 0,
                    tasks::FutexWait::Changed => -EAGAIN,
                    tasks::FutexWait::TimedOut => -ETIMEDOUT,
                    tasks::FutexWait::Signal if deliverable() == 0 => continue, // เป็นของ thread อื่น
                    tasks::FutexWait::Signal | tasks::FutexWait::Stopped => -EINTR,
                };
            }
        }
        1 | 10 => tasks::futex_wake(key, value as usize) as i64,
        3 | 4 => {
            // requeue: ปลุก value ตัว ที่เหลือย้ายไปรอที่อื่น เราปลุกไปเลยทั้งสองกลุ่ม (ตื่นเกินได้ ทุกคนเช็กเงื่อนไขซ้ำเอง)
            if operation & 0x7F == 4 && user_slice(address, 4).and_then(|b| u32_at(&b, 0)) != Some(third as u32) {
                return -EAGAIN;
            }
            tasks::futex_wake(key, (value as usize).saturating_add(timeout as u32 as usize)) as i64
        }
        // wake_op: แก้ค่าที่ second ในจังหวะเดียว ปลุกคนที่รอ address แล้วถ้าค่าเดิมของ second เข้าเงื่อนไข ปลุกคนที่รอ second ด้วย
        // (glib ใช้กับทุกคำสั่งที่ส่งข้าม thread) third = คำสั่ง 4 บิต, เงื่อนไข 4 บิต, ตัวเลขของแต่ละอย่าง 12 บิต
        5 => {
            let bits = |at: u32| ((third as u32) << (20 - at)) as i32 >> 20; // 12 บิตมีเครื่องหมาย เริ่มที่บิต at
            let (code, test, limit) = (third as u32 >> 28, third as u32 >> 24 & 15, bits(0));
            let by = if code & 8 != 0 { 1i32.wrapping_shl(bits(12) as u32) } else { bits(12) };
            if code & 7 > 4 || test > 5 {
                return -ENOSYS;
            }
            if second % 4 != 0 {
                return -EINVAL;
            }
            let Some(mut room) = user_room(second, 4) else { return -EFAULT };
            // SAFETY: 4 ไบต์นี้เป็นของโปรแกรมและตรงแนว thread อื่นแก้พร้อมกันได้ จึงต้องแก้แบบ atomic
            let word = unsafe { core::sync::atomic::AtomicI32::from_ptr(room.as_mut_ptr() as *mut i32) };
            let old = word.try_update(Ordering::SeqCst, Ordering::SeqCst, |v| {
                Some(match code & 7 {
                    0 => by,
                    1 => v.wrapping_add(by),
                    2 => v | by,
                    3 => v & !by,
                    _ => v ^ by,
                })
            });
            drop(room);
            let old = old.unwrap_or(0);
            let also = [old == limit, old != limit, old < limit, old <= limit, old > limit, old >= limit][test as usize];
            let mut woken = tasks::futex_wake(key, value as usize);
            if also {
                woken += tasks::futex_wake(vm::futex_key(second, operation & 128 != 0), timeout as u32 as usize);
            }
            woken as i64
        }
        _ => -ENOSYS,
    }
}

// ---------- ตารางเลขของ Linux ----------

pub fn handle(number: u64, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> i64 {
    let path = |folder, name, work: &dyn Fn(&str) -> i64| path_at(folder, name).map_or_else(|e| e, |p| work(&p));
    if let Some(result) = socket::handle(number, a, b, c, d, e, f).or_else(|| more::handle(number, a, b, c, d, e, f)) {
        return result;
    }
    match number {
        0 => read(a, b, c, None),
        1 => write(a, b, c, None),
        2 => open(HERE, a, b, c),
        257 => open(a, b, c, d),
        85 => open(HERE, a, 0x241, b), // creat
        3 => match state(|s| s.fds.get_mut(a as usize).and_then(|f| f.take())) {
            Some(fd) => {
                socket::forget(&fd);
                unlock_closed(&fd.object.0);
                close_fd(fd) // socket: คนสุดท้ายที่ถืออยู่ = วางสาย
            }
            None => -EBADF,
        },
        4 | 6 => put_stat(b, path_at(HERE, a).and_then(|p| stat_path(&p, number == 4))), // stat, lstat
        5 => put_stat(b, stat_fd(a)),
        262 => put_stat(c, stat_at(a, b, d)),
        332 => put_statx(e, stat_at(a, b, c)),
        8 => seek(a, b as i64, c),
        9 => map(a, b, c, d, e, f),
        10 => protect(a, b, c),
        11 => unmap(a, b),
        12 => brk(a),
        13 => signal_action(a, b, c),
        14 => signal_mask(a, b, c),
        127 => put(a, &(state(|s| s.pending) | thread(|t| t.pending)).to_le_bytes()),
        131 => {
            // sigaltstack: stack สำรองไว้รับ signal (ที่อยู่, ธง, ขนาด) ธง 2 = ไม่ใช้
            let new = if a == 0 { None } else {
                let Some(raw) = user_slice(a, 24) else { return -EFAULT };
                let v = |i: usize| u64_at(&raw, i * 8).unwrap_or(0);
                Some(if v(1) & 2 != 0 { (0, 0) } else { (v(0), v(2)) })
            };
            let old = thread(|t| new.map_or(t.alt, |n| core::mem::replace(&mut t.alt, n)));
            if b == 0 { 0 } else { put(b, &words(&[old.0, if old.1 == 0 { 2 } else { 0 }, old.1])) }
        }
        34 | 130 => {
            // pause / rt_sigsuspend: หลับจนมี signal (130 เปลี่ยน mask ชั่วคราวให้ด้วย)
            if number == 130 {
                let Some(mask) = user_slice(a, 8).and_then(|b| u64_at(&b, 0)) else { return -EFAULT };
                thread(|t| t.before_suspend = Some(core::mem::replace(&mut t.blocked, mask & !bit(SIGKILL))));
            }
            loop {
                if let Err(e) = wait(tasks::event_count(), u64::MAX) {
                    return e;
                }
            }
        }
        61 => wait4(a as i32, b, c, d),
        16 => control(a, b as u32 as u64, c),
        17 => read(a, b, c, Some(d)),
        18 => write(a, b, c, Some(d)),
        19 => vector(a, b, c, None, false),
        20 => vector(a, b, c, None, true),
        // p...v มีตำแหน่ง, p...v2 มีธงด้วย (0x20 = ไม่ต่อท้าย ซึ่งเราทำอยู่แล้ว) ตำแหน่ง -1 = ต่อจากเดิม
        295 | 296 if d > i64::MAX as u64 => -EINVAL,
        295 => vector(a, b, c, Some(d), false),
        296 => vector(a, b, c, Some(d), true),
        327 | 328 if f & !0x20 != 0 => -95, // EOPNOTSUPP
        327 => vector(a, b, c, Some(d).filter(|&d| d != u64::MAX), false),
        328 => vector(a, b, c, Some(d).filter(|&d| d != u64::MAX), true),
        21 => access(HERE, a, b),
        269 | 439 => access(a, b, c),
        22 => make_pipe(a, 0),
        293 => make_pipe(a, b),
        24 => {
            tasks::yield_now();
            0
        }
        25 => remap(a, b, c, d),
        27 => {
            // mincore: ตอบทีละไม่เกิน 1 GB (คำตอบ 256 KB) กันขอทีเดียวทั้งที่อยู่
            let (Some((from, to)), Some(space)) = (asked(a, b.min(1 << 30)), tasks::current_space()) else { return -EINVAL };
            match space.with(|m| m.resident(from, to)) {
                Some(answer) if b <= 1 << 30 => put(c, &answer),
                _ => -ENOMEM,
            }
        }
        28 => advise(a, b, c),
        26 => {
            // msync: ที่เขียนผ่าน mmap ลงไฟล์ (โปรแกรมอื่นเห็นอยู่แล้ว) 4 = รอจนลงดิสก์
            let (Some((from, to)), Some(space)) = (asked(a, b), tasks::current_space()) else { return -EINVAL };
            if c & !7 != 0 || c & 5 == 5 {
                return -EINVAL;
            }
            if !space.with(|m| m.covers(from, to)) {
                return -ENOMEM;
            }
            if c & 4 != 0 {
                fs::sync();
            }
            0
        }
        149..=152 | 325 => 0, // mlock ฯลฯ: ไม่รับประกัน แต่ไม่ผิด
        221 | 273 => 0, // fadvise set_robust_list
        319 if b & !3 != 0 => -EINVAL, // ธงที่เราไม่รู้จัก (โปรแกรมลองส่งมั่วเพื่อดูว่าเคอร์เนลรุ่นไหน ต้องปฏิเสธ)
        319 => match fs::open_nameless() {
            // memfd_create: ไฟล์ที่ไม่มีชื่อ ใช้เป็นหน่วยความจำร่วม
            Ok(h) => {
                let seals = Some(Arc::new(AtomicU32::new(if b & 2 != 0 { 0 } else { more::SEAL_SEAL }))); // MFD_ALLOW_SEALING
                let file = File { path: String::from("memfd"), handle: Arc::new(h), pos: 0, readable: true, writable: true, append: false, seals };
                add_fd(Object::File(Arc::new(SpinLock::new(file))), if b & 1 != 0 { 0x80002 } else { 2 }, 0)
            }
            Err(e) => errno(e),
        },
        // xattr (ข้อมูลเสริมติดไฟล์): เรายังไม่เก็บ ตอบแบบระบบไฟล์ที่ไม่มี โปรแกรมจะข้ามไปเอง
        194..=196 => 0,
        188..=193 | 197..=199 => -95, // EOPNOTSUPP
        // sync_file_range: "เริ่มเขียนช่วงนี้ลงดิสก์ได้แล้ว" งานบันทึกของเราทำเองทุก 0.2 วินาทีอยู่แล้ว
        277 => if object(a).is_some() { 0 } else { -EBADF },
        74 | 75 | 162 | 306 => {
            // fsync fdatasync sync syncfs: กลับมาเมื่อลงดิสก์แล้วจริง
            if let (74 | 75, Some(Object::File(file))) = (number, object(a)) {
                let e = flush(&file);
                if e < 0 {
                    return e;
                }
            }
            fs::sync();
            0
        }
        280 => set_times(a, b, c, d, 1_000_000_000),
        261 => set_times(a, b, c, 0, 1_000_000),
        235 => set_times(HERE, a, b, 0, 1_000_000),
        132 => {
            // utime(path, {atime, mtime}) เป็นวินาทีล้วน
            let times = if b == 0 { None } else { user_slice(b, 16).map(|t| (u64_at(&t, 0).unwrap_or(0) as u32, u64_at(&t, 8).unwrap_or(0) as u32)) };
            let now = crate::tls::unix_now() as u32;
            let (atime, mtime) = times.unwrap_or((now, now));
            path(HERE, a, &|p| simple(FS.lock().set_times(p, Some(atime), Some(mtime), true)))
        }
        32 => match state(|s| s.fds.get(a as usize).cloned().flatten()) {
            Some(fd) => install(Fd { cloexec: false, ..fd }, 0),
            None => -EBADF,
        },
        33 => duplicate(a, b, 0),
        292 => if a == b { -EINVAL } else { duplicate(a, b, c) },
        35 => sleep(a),
        230 => {
            if b & 1 != 0 {
                // TIMER_ABSTIME: รอถึงจุดเวลานั้น
                let now = clock(a).map_or(0, |(s, n)| s * TIMER_HZ + n * TIMER_HZ / 1_000_000_000);
                return match read_time(c) {
                    Ok(t) => sleep_until(ticks().saturating_add(t.saturating_sub(now))),
                    Err(e) => e,
                };
            }
            sleep(c)
        }
        39 => tasks::current_process() as i64,
        186 => tasks::current_id() as i64, // gettid
        110 => state(|s| s.parent).max(1) as i64,
        60 => leave_thread((a as u32 & 0xFF) << 8),
        231 => leave((a as u32 & 0xFF) << 8),
        37 => (set_alarm(Some(((a as u32 as u64).saturating_mul(TIMER_HZ), 0))).0.div_ceil(TIMER_HZ)) as i64, // alarm (วินาที)
        36 | 38 => {
            // getitimer / setitimer แบบเวลาจริง: struct itimerval = ซ้ำทุก (วินาที, ไมโครวินาที), ครั้งแรกในอีก (วินาที, ไมโครวินาที)
            if a != 0 {
                return -EINVAL; // แบบนับเวลา CPU: ยังไม่มี
            }
            let new = if number == 36 || b == 0 {
                None
            } else {
                let Some(raw) = user_slice(b, 32) else { return -EFAULT };
                let v = |i: usize| u64_at(&raw, i * 8).unwrap_or(0);
                let time = |s: u64, us: u64| s.saturating_mul(TIMER_HZ).saturating_add(us.saturating_mul(TIMER_HZ).div_ceil(1_000_000)).min(1 << 40);
                Some((time(v(2), v(3)), time(v(0), v(1))))
            };
            let (left, every) = set_alarm(new);
            let out = if number == 36 { b } else { c };
            let us = 1_000_000 / TIMER_HZ;
            if out == 0 { 0 } else { put(out, &words(&[every / TIMER_HZ, every % TIMER_HZ * us, left / TIMER_HZ, left % TIMER_HZ * us])) }
        }
        62 => kill(a as i32, b as u32),
        200 => kill_thread(a as u32, b as u32),
        234 => kill_thread(b as u32, c as u32),
        63 => {
            let mut out = [0u8; 390];
            for (i, text) in ["Linux", "myos", "5.15.0-myrustos", "#1 My Rust OS", "x86_64", "(none)"].iter().enumerate() {
                out[i * 65..i * 65 + text.len()].copy_from_slice(text.as_bytes());
            }
            put(a, &out)
        }
        72 => file_control(a, b, c),
        73 => flock(a, b),
        76 | 77 => {
            // truncate / ftruncate
            if b as usize > fs::MAX_FILE {
                return -EFBIG;
            }
            if number == 76 {
                return path(HERE, a, &|p| {
                    let allowed = FS.lock().check(p, fs::W); // แยกบรรทัด: กุญแจต้องคืนก่อน open_handle ซึ่งขอกุญแจเดียวกัน
                    match allowed.and_then(|_| fs::open_handle(p)) {
                        Ok(h) => simple(h.set_len(b as usize).and_then(|_| h.flush())),
                        Err(e) => errno(e),
                    }
                });
            }
            match object(a) {
                Some(Object::File(file)) => {
                    let f = file.lock();
                    if !f.writable {
                        return -EINVAL;
                    }
                    let (handle, seals) = (f.handle.clone(), f.sealed().unwrap_or(0));
                    drop(f);
                    if seals & more::SEAL_GROW != 0 && b as usize > handle.len() || seals & more::SEAL_SHRINK != 0 && (b as usize) < handle.len() {
                        return -EPERM;
                    }
                    simple(handle.set_len(b as usize))
                }
                Some(_) => -EINVAL,
                None => -EBADF,
            }
        }
        79 => {
            let text = state(|s| format!("/{}\0", seen(&s.root, &s.cwd)));
            if text.len() as u64 > b {
                return -ERANGE;
            }
            match put(a, text.as_bytes()) {
                0 => text.len() as i64,
                e => e,
            }
        }
        80 => path(HERE, a, &change_folder),
        81 => match object(a) {
            Some(Object::Folder { path, .. }) => change_folder(&path),
            Some(_) => -ENOTDIR,
            None => -EBADF,
        },
        82 => rename(HERE, a, HERE, b, 0),
        264 => rename(a, b, c, d, 0),
        316 => rename(a, b, c, d, e),
        83 => path(HERE, a, &|p| make_folder(p, b)),
        258 => path(a, b, &|p| make_folder(p, c)),
        84 => path(HERE, a, &|p| remove(p, true)),
        87 => path(HERE, a, &|p| remove(p, false)),
        263 => path(a, b, &|p| remove(p, c & 0x200 != 0)),
        86 => link(HERE, a, HERE, b),
        265 => link(a, b, c, d),
        88 => symlink(a, HERE, b),
        266 => symlink(a, b, c),
        89 => read_link(HERE, a, b, c),
        267 => read_link(a, b, c, d),
        90 => path(HERE, a, &|p| simple(FS.lock().chmod(p, b as u16 & 0o7777))),
        268 => path(a, b, &|p| simple(FS.lock().chmod(p, c as u16 & 0o7777))),
        91 | 93 => {
            // fchmod / fchown: ที่ fd (ไฟล์ที่ไม่มีชื่อแล้วไม่มีผลกับใคร)
            let path = match object(a) {
                Some(Object::File(file)) => file.lock().path.clone(),
                Some(Object::Folder { path, .. }) => path,
                Some(_) => return 0,
                None => return -EBADF,
            };
            if path.is_empty() || !FS.lock().exists(&path) {
                return 0;
            }
            if number == 93 { change_owner(&path, b, c) } else { simple(FS.lock().chmod(&path, b as u16 & 0o7777)) }
        }
        92 => path(HERE, a, &|p| change_owner(p, b, c)),
        // lchown / AT_SYMLINK_NOFOLLOW: เจ้าของของตัวทางลัดไม่มีผลอะไร ข้ามไป
        94 | 260 if path_at(if number == 94 { HERE } else { a }, if number == 94 { a } else { b }).is_ok_and(|p| (number == 94 || e & 0x100 != 0) && FS.lock().read_link(&p).is_ok()) => 0,
        94 => path(HERE, a, &|p| change_owner(p, b, c)),
        // fchownat ที่ fd เลย: ชื่อว่าง + AT_EMPTY_PATH
        260 if e & 0x1000 != 0 && text_at(b).is_ok_and(|t| t.is_empty()) => handle(93, a, c, d, 0, 0, 0),
        452 if d & 0x1000 != 0 && text_at(b).is_ok_and(|t| t.is_empty()) => handle(91, a, c, 0, 0, 0, 0),
        452 => path(a, b, &|p| simple(FS.lock().chmod(p, c as u16 & 0o7777))), // fchmodat2
        260 => path(a, b, &|p| change_owner(p, c, d)),
        95 => {
            let old = state(|s| s.umask);
            share(|s| s.umask = a as u16 & 0o777);
            old as i64
        }
        96 => {
            let (s, n) = clock(0).unwrap_or((0, 0));
            if a == 0 { 0 } else { put(a, &words(&[s, n / 1000])) }
        }
        201 => {
            let s = clock(0).map_or(0, |t| t.0);
            if a != 0 && put(a, &s.to_le_bytes()) < 0 { -EFAULT } else { s as i64 }
        }
        228 => clock(a).map_or(-EINVAL, |(s, n)| put(b, &words(&[s, n]))),
        229 => if b == 0 { 0 } else { put(b, &words(&[0, if matches!(a, 5 | 6) { 1_000_000_000 / TIMER_HZ } else { 1 }])) },
        99 => {
            let mut out = [0u8; 112];
            let memory = crate::heap::stats();
            for (at, v) in [(0, ticks() / TIMER_HZ), (32, memory.size as u64), (40, crate::heap::free_bytes() as u64), (64, crate::swap::usage().1 as u64 * PAGE), (72, crate::swap::free() as u64 * PAGE)] {
                out[at..at + 8].copy_from_slice(&v.to_le_bytes());
            }
            out[80..82].copy_from_slice(&1u16.to_le_bytes());
            out[104..108].copy_from_slice(&1u32.to_le_bytes()); // หน่วยของตัวเลขข้างบน = 1 ไบต์
            put(a, &out)
        }
        109 => {
            // setpgid(pid, กลุ่ม) 0 = ตัวเอง
            let me = tasks::current_process();
            let target = if a == 0 { me } else { a as u32 };
            let group = if b == 0 { target } else { b as u32 };
            match STATES.lock().iter_mut().find(|s| s.pid == target && (s.pid == me || s.parent == me)) {
                Some(s) => {
                    s.group = group;
                    0
                }
                None => -ESRCH,
            }
        }
        111 => state(|s| s.group) as i64,
        121 => STATES.lock().iter().find(|s| if a == 0 { s.pid == tasks::current_process() } else { s.pid == a as u32 }).map_or(-ESRCH, |s| s.group as i64),
        112 => state(|s| {
            // setsid: เริ่ม session ใหม่ ไม่มีเทอร์มินัลประจำจนกว่าจะเปิด
            if s.group == s.pid && s.session == s.pid {
                return -EPERM;
            }
            (s.group, s.session, s.pty) = (s.pid, s.pid, None);
            s.pid as i64
        }),
        124 => {
            let me = tasks::current_process();
            STATES.lock().iter().find(|s| s.pid == if a == 0 { me } else { a as u32 }).map_or(-ESRCH, |s| s.session as i64)
        }
        137 | 138 => {
            // statfs: ขนาดดิสก์ (หน่วย 4096)
            let (used, capacity) = crate::storage::info().map_or((0, 64 << 20), |d| (d.used as u64, d.capacity as u64));
            let free = crate::storage::free().unwrap_or(capacity.saturating_sub(used)) / PAGE;
            put(b, &words(&[0xEF53, PAGE, capacity / PAGE, free, free, 65536, 60000, 0, 255, PAGE, 0, 0, 0, 0, 0]))
        }
        158 => match a {
            // arch_prctl: 0x1002 = ตั้ง fs (TLS ของ libc), 0x1003 = อ่าน
            0x1002 if in_user(b, 8) => {
                tasks::set_fs_base(b);
                0
            }
            _ => -EINVAL,
        },
        202 => futex(a, b, c, d, e, f),
        140 if a == 0 => tasks::nice_of(b as u32).map_or(-ESRCH, |(nice, _)| 20 - nice as i64), // getpriority: ตัวเลขดิบของ Linux คือ 1-40
        141 if a == 0 => {
            // setpriority: เจ้าของลดความสำคัญของตัวเองได้ เพิ่มได้แค่ root
            let (me, nice) = (tasks::cred(), (c as i32).clamp(-20, 19) as i8);
            match tasks::nice_of(b as u32) {
                None => -ESRCH,
                Some((_, uid)) if uid != me.uid && !me.is_root() => -EPERM,
                Some((now, _)) if nice < now && !me.is_root() => -EACCES,
                Some(_) => {
                    tasks::set_nice(b as u32, nice);
                    0
                }
            }
        }
        140 | 141 => -EINVAL,
        204 => {
            // sched_getaffinity: คอร์ที่ใช้ได้ หนึ่งบิตต่อคอร์
            let mask = (1u64 << tasks::cores().min(63)) - 1;
            if b < 8 { -EINVAL } else if put(c, &mask.to_le_bytes()) < 0 { -EFAULT } else { 8 }
        }
        217 => list_folder(a, b, c),
        218 => {
            // set_tid_address: thread นี้จบเมื่อไร เขียน 0 ที่นี่แล้วปลุกคนรอ
            tasks::set_clear_tid(if a % 4 == 0 && user_slice(a, 4).is_some() { a } else { 0 });
            tasks::current_id() as i64
        }
        // membarrier: ให้ทุก thread ของโปรแกรมเห็นการเขียนหน่วยความจำตรงกัน (0 = ถามว่าทำอะไรได้)
        324 => match a {
            0 => 1 << 3 | 1 << 4,
            8 => {
                let space = tasks::current_space();
                if let Some(space) = space {
                    tasks::flush_everywhere(space.cr3); // การขัดจังหวะคอร์อื่นเป็นกำแพงในตัว
                }
                0
            }
            16 => 0,
            _ => -EINVAL,
        },
        318 => match user_room(a, b.min(1 << 20)) {
            Some(mut out) => {
                crate::random::fill(&mut out);
                out.len() as i64
            }
            None => -EFAULT,
        },
        _ => {
            serial_println!("linux: system call {} is not supported yet", number);
            -ENOSYS
        }
    }
}

fn change_folder(path: &str) -> i64 {
    if path == cage::VOID {
        share(|s| s.cwd = String::from(cage::VOID));
        return 0;
    }
    let mut path = settle(String::from(path));
    while let Some(Node::Link(_, Some(to))) = proc::node(&path) {
        path = to;
    }
    let path = &*path;
    let made_up = matches!(proc::node(path), Some(Node::Folder(_)));
    let fs = FS.lock();
    if !path.is_empty() && !made_up {
        match fs.stat(path) {
            Ok(e) if !e.is_dir => return -ENOTDIR,
            Ok(_) => {}
            Err(e) => return errno(e),
        }
        if let Err(e) = fs.check(path, fs::X) {
            return errno(e);
        }
    }
    let real = fs.real(path, true).into_owned();
    drop(fs);
    share(|s| s.cwd = real.clone());
    0
}

// เปลี่ยนราก/โฟลเดอร์ปัจจุบัน/umask ของโปรแกรมนี้ และของตัวที่ใช้ชุดเดียวกัน (CLONE_FS) คืน pid ที่เปลี่ยน
fn share(change: impl Fn(&mut State)) -> Vec<u32> {
    let group = state(|s| s.fs);
    STATES.lock().iter_mut().filter(|s| s.fs == group).map(|s| {
        change(s);
        s.pid
    }).collect()
}

fn make_folder(path: &str, mode: u64) -> i64 {
    match fs::mkdir_any(path) {
        Ok(()) => {
            let _ = FS.lock().chmod(path, mode as u16 & 0o777 & !state(|s| s.umask));
            0
        }
        Err(e) => errno(e),
    }
}

fn remove(path: &str, folder: bool) -> i64 {
    if !FS.lock().exists(path) {
        return -ENOENT;
    }
    // แยกบรรทัดไว้ก่อน match: กุญแจที่ขอในวงเล็บของ match จะถูกถือจนจบทั้ง match แล้ว remove_any รอกุญแจเดิมตลอดไป
    let is_folder = FS.lock().is_real_dir(path);
    match (is_folder, folder) {
        (true, false) => -EISDIR,
        (false, true) => -ENOTDIR,
        _ => match fs::remove_any(path) {
            Ok(()) => {
                renamed(path, "");
                0
            }
            Err(e) => errno(e),
        },
    }
}

// ไฟล์ที่โปรแกรมไหนเปิดค้างอยู่ต้องตามชื่อใหม่ไปด้วย (to ว่าง = ถูกลบ) ไม่งั้นตอนปิดจะเขียนกลับไปที่ชื่อเก่า
fn renamed(from: &str, to: &str) {
    let open: Vec<Arc<SpinLock<File>>> = STATES.lock().iter().flat_map(|s| s.fds.iter().flatten()).filter_map(|f| if let Object::File(file) = &f.object.0 { Some(file.clone()) } else { None }).collect();
    for file in open {
        let mut f = file.lock();
        if f.path == from {
            f.path = String::from(to);
            f.handle.moved(to);
        }
    }
}

// rename ของ Unix ทับไฟล์ปลายทางที่มีอยู่ได้ในจังหวะเดียว flags 1 = ห้ามทับ (renameat2)
fn rename(from_folder: u64, from: u64, to_folder: u64, to: u64, flags: u64) -> i64 {
    let (from, to) = match (path_at(from_folder, from), path_at(to_folder, to)) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    if flags & !1 != 0 {
        return -EINVAL; // สลับสองชื่อ: ยังไม่มี
    }
    if flags & 1 != 0 && FS.lock().exists(&to) {
        return -EEXIST;
    }
    let result = if fs::is_mounted(&from) || fs::is_mounted(&to) {
        // FAT เปลี่ยนชื่อทับไม่ได้: ลบของเดิมก่อน
        if !fs::cross_disk(&from, &to) && from != to && FS.lock().exists(&to) && !FS.lock().is_dir(&to) {
            let _ = fs::remove_any(&to);
        }
        fs::rename_any(&from, &to)
    } else {
        FS.lock().replace(&from, &to)
    };
    if result.is_ok() && from != to {
        renamed(&to, "");
        renamed(&from, &to);
    }
    simple(result)
}

fn read_link(folder: u64, name: u64, out: u64, room: u64) -> i64 {
    let text = match path_at(folder, name) {
        Ok(p) => match proc::node(&p) {
            Some(Node::Link(text, _)) => text,
            Some(Node::Opened(object)) => proc::describe(&object),
            Some(_) => return -EINVAL,
            None => {
                let found = FS.lock().read_link(&p);
                match found {
                    Ok(target) => target,
                    Err(FsError::InvalidName) => return -EINVAL, // มีอยู่ แต่ไม่ใช่ลิงก์
                    Err(e) => return errno(e),
                }
            }
        },
        Err(e) => return e,
    };
    let n = text.len().min(room as usize);
    if put(out, &text.as_bytes()[..n]) < 0 { -EFAULT } else { n as i64 }
}

fn link(from_folder: u64, from: u64, to_folder: u64, to: u64) -> i64 {
    match (path_at(from_folder, from), path_at(to_folder, to)) {
        (Ok(from), Ok(to)) => match FS.lock().link(&from, &to) {
            Err(FsError::IsFolder) => -EPERM,
            result => simple(result),
        },
        (Err(e), _) | (_, Err(e)) => e,
    }
}

fn symlink(target: u64, folder: u64, name: u64) -> i64 {
    match (text_at(target), path_at(folder, name)) {
        (Ok(target), Ok(name)) => simple(FS.lock().symlink(&target, &name)),
        (Err(e), _) | (_, Err(e)) => e,
    }
}

// utimensat/utimes: times = {atime (วินาที, เศษ), mtime} หรือ 0 = ตอนนี้ทั้งคู่ เศษพิเศษ: NOW, OMIT (ไม่เปลี่ยน)
fn set_times(folder: u64, name: u64, times: u64, flags: u64, unit: u64) -> i64 {
    let now = crate::tls::unix_now() as u32;
    let mut set = [Some(now); 2];
    if times != 0 {
        let Some(raw) = user_slice(times, 32) else { return -EFAULT };
        for (i, slot) in set.iter_mut().enumerate() {
            let (seconds, part) = (u64_at(&raw, i * 16).unwrap_or(0), u64_at(&raw, i * 16 + 8).unwrap_or(0));
            *slot = match part {
                0x3FFF_FFFF if unit == 1_000_000_000 => Some(now),
                0x3FFF_FFFE if unit == 1_000_000_000 => None,
                _ => Some(seconds as u32),
            };
        }
    }
    let path = if name == 0 {
        // futimens: ที่ fd
        match object(folder) {
            Some(Object::File(file)) => {
                flush(&file); // เขียนเนื้อที่ค้างก่อน ไม่งั้นตอนปิดไฟล์เวลาจะกลายเป็นตอนนั้น
                let path = file.lock().path.clone();
                path
            }
            Some(Object::Folder { path, .. }) => path,
            Some(_) => return 0,
            None => return -EBADF,
        }
    } else {
        match path_at(folder, name) {
            Ok(p) => p,
            Err(e) => return e,
        }
    };
    if path.is_empty() && name == 0 || proc::node(&path).is_some() || fs::is_mounted(&path) {
        return 0;
    }
    simple(FS.lock().set_times(&path, set[0], set[1], flags & 0x100 == 0))
}

fn change_owner(path: &str, uid: u64, gid: u64) -> i64 {
    let mut fs = FS.lock();
    let keep = |new: u64, old: u32| if new as u32 == u32::MAX { old } else { new as u32 };
    simple(fs.stat(path).and_then(|e| fs.chown(path, keep(uid, e.meta.uid), keep(gid, e.meta.gid))))
}
