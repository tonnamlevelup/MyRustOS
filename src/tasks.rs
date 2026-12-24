// tasks.rs — multitasking: หลายงานผลัดกันใช้ CPU (ทุกคอร์)
//
// แนวคิด OS:
// - "งาน" (task) = โค้ดที่กำลังทำงาน + สถานะของมัน (ค่าในรีจิสเตอร์ทุกตัว + stack ของตัวเอง)
//   ถ้าเก็บสถานะนี้ไว้ได้ ก็หยุดงานกลางทางแล้วกลับมาทำต่อทีหลังได้ เหมือนคั่นหน้าหนังสือ
// - "context switch" = เก็บสถานะงานที่ทำอยู่ แล้วโหลดสถานะงานอื่นขึ้นมาแทน
// - ทำตอนไหน: ตอนเกิด interrupt! stub ใน interrupts.rs บันทึกรีจิสเตอร์ทุกตัวลง stack ไว้แล้ว (InterruptFrame + fxsave)
//   เราแค่ก๊อปก้อนนั้นเก็บไว้ในตารางงาน แล้วก๊อปก้อนของงานถัดไปวางทับ พอ stub คืนรีจิสเตอร์และ iretq
//   CPU ก็ไปทำงานอีกตัวทันที (รวมถึงเปลี่ยน RSP ไปใช้ stack ของงานนั้น)
// - "preemptive" = timer interrupt (100 ครั้ง/วินาที) บังคับสลับงาน งานที่วนไม่หยุดจึงยึด CPU ไว้คนเดียวไม่ได้
//   งานยังยอมคืน CPU เองได้ด้วย (yield) ผ่าน software interrupt 0x30 เช่นตอนรอ หรือหลับ (sleep)
// - "scheduler" = ตัวเลือกว่างานไหนได้ทำต่อ ของเราเป็นแบบ "ใครได้น้อยสุดได้ก่อน" (แนวคิดเดียวกับ CFS ของ Linux):
//   จดว่าแต่ละงานใช้ CPU ไปเท่าไร (Slot.used) งานสำคัญ (nice ต่ำ) เวลาเดินช้า งานเบื้องหลัง (nice สูง) เวลาเดินเร็ว
//   งานที่หลับบ่อยแล้วตื่นมาทำนิดเดียว (แอปที่รอเมาส์) จึงได้ CPU ก่อนงานที่คำนวณยาว ๆ เองโดยไม่ต้องตั้งอะไร
//   + ให้ desktop (งาน 0) ได้ก่อนทันทีที่มีแป้นพิมพ์/เมาส์/เวลาปลุก หน้าจอจึงลื่นแม้มีงานหนักอยู่เบื้องหลัง
// - งาน "idle" (งาน 1) ทำงานเมื่อไม่มีใครพร้อมเลย: สั่ง hlt ให้ CPU พัก เวลาที่ idle ได้ = CPU ว่าง
//
// งานของเคอร์เนลอยู่ใน ring 0 และใช้หน่วยความจำร่วมกัน (เรียกว่า kernel thread)
// งานของโปรแกรมผู้ใช้ (process.rs) อยู่ ring 3 มีหน่วยความจำของตัวเอง หนึ่งโปรแกรมมีได้หลาย thread:
// - thread = งานหนึ่งช่องในตารางนี้ มีรีจิสเตอร์ + stack ของตัวเอง แต่ใช้ตารางหน้า (cr3) ชุดเดียวกับโปรแกรม
// - ช่อง process = หมายเลขของ thread แรก (= pid ของโปรแกรม) ใช้บอกว่าช่องไหนเป็นพวกเดียวกัน
// - thread แรกจบ หรือ thread ไหน crash = ทั้งโปรแกรมจบ (แบบ Linux)
//
// หลายคอร์ (smp.rs ปลุกให้):
// - ทุกคอร์หยิบงานจากตารางเดียวกันนี้ แต่ละคอร์จำแค่ว่าตัวเองกำลังทำช่องไหน (Core.current)
// - desktop ทำบนคอร์แรกเสมอ (คอร์ที่รับคีย์บอร์ด/เมาส์) งานอื่นไปคอร์ไหนก็ได้ที่ว่าง
// - on_core = ช่องนี้กำลังรันอยู่บนคอร์หนึ่ง หรือสถานะยังเก็บไม่เสร็จ: คอร์อื่นห้ามหยิบ และห้ามคืน stack ของมัน
//
// กฎสำคัญ: ตารางงานถูกแตะทั้งใน interrupt และในงานปกติ จากหลายคอร์ ต้องทำสองอย่างทุกครั้ง (ฟังก์ชัน with):
// - ปิด interrupt (cli) กันคอร์ตัวเองแทรก แล้วถือกุญแจ TABLE_LOCK กันคอร์อื่น
// ห้ามขอ/คืน heap ระหว่างนั้น (ถ้า heap ถูกล็อกอยู่โดยงานบนคอร์นี้จะค้างตลอดกาล)
// - จะหลับ (yield) ต้องปล่อย TABLE_LOCK ก่อน (ฟังก์ชัน block) เพราะ interrupt ที่สลับงานต้องถือกุญแจเอง

use crate::interrupts::InterruptFrame;
use crate::strbuf::StrBuf;
use alloc::boxed::Box;
use alloc::string::String;
use crate::users::Cred;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::arch::asm;
use core::fmt::Write;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

pub const MAX_TASKS: usize = 1024;
pub const MAX_THREADS: usize = 768; // thread ต่อโปรแกรม
// 512 KiB ต่องาน: งานเข้ารหัส HTTPS (rustls) ใช้ stack เยอะ ล้นแล้วชนหน้ากันชน = จบแค่งานนั้นพร้อมบอกสาเหตุ
pub const STACK_SIZE: usize = 512 * 1024;
// thread ของโปรแกรมใช้ stack เคอร์เนลแค่ตอนเรียก system call: วัดแล้วลึกสุด 18 KiB (linuxtest, NetSurf, git, Python)
pub const USER_STACK: usize = 128 * 1024;
pub const YIELD_VECTOR: u64 = 0x30;
const DESKTOP: usize = 0;
// ช่องท้ายตาราง: งาน idle ของแต่ละคอร์ (คอร์ 0 = MAX_TASKS, คอร์ 1 = MAX_TASKS + 1, ...)
const IDLE: usize = MAX_TASKS;
use crate::gdt::{cpu_id, MAX_CPUS};
const SLOTS: usize = MAX_TASKS + MAX_CPUS;
const IDLE_ID: u32 = 1; // ps แสดง idle ทุกคอร์รวมเป็นแถวเดียว

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Finished, // ทำจนจบเอง
    Stopped,  // ถูกสั่งหยุด (kill)
    Crashed,  // เกิด exception หรือ panic: ปิดแค่งานนี้ ระบบยังอยู่
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Free,          // ช่องว่าง
    Ready,         // พร้อมทำงาน (หรือกำลังทำอยู่)
    Sleeping(u64), // หลับถึง tick ที่เท่าไร
    Waiting,       // desktop รอ interrupt ถัดไป (แป้นพิมพ์ เมาส์ หรือ timer)
    Parked,        // งานช่วยของเคอร์เนล หลับจนกว่าจะถูก unpark (ไม่มีเวลาปลุก)
    Futex { key: (u32, u64), until: u64 }, // thread หลับรอให้ thread อื่นปลุกที่ address นี้ (until = tick ที่เลิกรอ)
    Done(Exit),    // จบแล้ว รอคนมารับผล (ถ้ายังไม่มีใครรับ เรียกว่า zombie แบบ Unix)
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            State::Free => "free",
            State::Ready => "running",
            State::Sleeping(_) => "sleeping",
            State::Waiting | State::Parked | State::Futex { .. } => "waiting",
            State::Done(Exit::Finished) => "done",
            State::Done(Exit::Stopped) => "stopped",
            State::Done(Exit::Crashed) => "crashed",
        }
    }
}

// สถานะ CPU ทั้งหมดของงานหนึ่ง: รีจิสเตอร์ FPU/SSE/AVX (ดู avx.rs ต้องอยู่ address หาร 64 ลงตัว) + รีจิสเตอร์ทั่วไป
// align(64) = บอก Rust ให้วาง struct นี้ที่ address หาร 64 ลงตัวเสมอ
#[repr(C, align(64))]
#[derive(Clone, Copy)]
pub struct Context {
    pub fx: [u8; crate::avx::AREA],
    pub frame: InterruptFrame,
}

// ทำไมทั้งโปรแกรมถึงจบ (จดไว้ที่ช่องของ thread แรก เพราะ terminal รอผลจากช่องนั้น)
#[derive(Clone, Copy)]
enum GroupEnd {
    Code(i32), // thread ไหนก็ได้เรียก exit(code)
    Crashed,   // thread ไหนก็ได้ทำผิด (เหตุอยู่ใน note)
}

struct Slot {
    id: u32,
    name: StrBuf<24>,
    state: State,
    context: Context,
    stack: *mut u8, // หน้าล่างสุดของ stack (ขอจาก heap) null = ไม่มี/คืนแล้ว
    stack_size: usize,
    killable: bool, // งานของผู้ใช้ สั่งหยุดได้ (งานระบบสั่งไม่ได้)
    stop: bool,     // มีคนขอให้หยุด งานต้องเช็กเองแล้วจบ (หยุดกะทันหันอาจทิ้งล็อกค้าง)
    detached: bool, // ไม่มีใครรอผล จบแล้วล้างช่องทิ้งได้เลย
    caged: bool,    // โปรแกรม Linux ที่อยู่ในกรง (linux_cage.rs): ทุก system call ต้องผ่านด่านก่อน
    cpu_ticks: u64, // ได้ CPU ไปกี่ tick รวม
    window_ticks: u32,
    cpu_percent: u32, // % CPU ในวินาทีที่แล้ว
    progress: u8,     // งานรายงานความคืบหน้าเองได้ 0-100
    started: u64,
    result: Option<String>, // ข้อความผลลัพธ์ตอนจบ
    note: StrBuf<72>,       // เหตุที่ crash (เขียนโดยไม่ใช้ heap เพราะเกิดใน interrupt ได้)
    // ---- โปรแกรมผู้ใช้ (process.rs) ----
    user: bool,                     // งานนี้เป็นโปรแกรม ring 3
    cr3: u64,                       // ตารางหน้าของงานนี้ (0 = ของเคอร์เนล)
    low: u64,                       // ตารางหน้าอีกชุดที่ใช้เฉพาะตอนโปรแกรมทำงาน (0 = ใช้ชุดเดียวกัน ดู vm::Space.low)
    space: Option<Arc<crate::vm::Space>>, // หน่วยความจำของโปรแกรม ทุก thread ถือร่วมกัน (คืนตอนคนสุดท้ายถูก reap)
    cred: Cred,                     // ทำในนามของใคร (ระบบไฟล์ใช้ตัดสินสิทธิ์)
    process: u32,                   // หมายเลขโปรแกรมที่ thread นี้สังกัด (0 = งานของเคอร์เนล)
    fs_base: u64,                   // ที่อยู่ข้อมูลส่วนตัวของ thread (TLS): โปรแกรมอ่านผ่านรีจิสเตอร์ fs
    clear_tid: u64,                 // จบแล้วเขียน 0 ที่นี่และปลุกคนรอ (pthread_join รอที่ช่องนี้)
    signal: bool,                   // มี signal มาถึงโปรแกรม: ถ้าหลับใน futex อยู่ให้ตื่นมาดู
    futex_woken: bool,              // ตื่นเพราะมีคนปลุก (ไม่ใช่หมดเวลา)
    group_end: Option<GroupEnd>,
    on_core: bool,
    nice: i8,   // -20 (สำคัญสุด) ถึง 19 (หลีกทางให้ทุกคน) งานลูกได้ค่าเดียวกับคนสร้าง
    spent: u64, // เวลา CPU ที่ใช้ไปจริง ไม่ถ่วง (รอบนาฬิกา TSC)
    used: u64,  // เวลา CPU ที่ใช้ไป ถ่วงน้ำหนักด้วย nice แล้ว (หน่วย = รอบนาฬิกา TSC)
    waits_for: u64, // กำลังรอกุญแจที่งานซึ่งใช้ stack นี้ถืออยู่ (0 = ไม่ได้รอ)
    realtime: bool, // งานที่ช้าไม่ได้ (เสียง): ตื่นแล้วได้ CPU ก่อนงานเบื้องหลังอื่น
    urgent: bool, // ทำงานที่ desktop รอผลอยู่: timer ไม่แย่ง CPU ไปให้งานอื่น
    user_context: Context,          // รีจิสเตอร์ของโปรแกรมตอนเรียก system call
}

impl Slot {
    const EMPTY: Slot = Slot {
        id: 0,
        name: StrBuf::new(),
        state: State::Free,
        // zeroed = เติม 0 ทุกไบต์ (unsafe เพราะไม่ใช่ทุก type ที่เป็น 0 ได้ แต่ตัวเลขล้วนเป็นได้)
        context: unsafe { core::mem::zeroed() },
        stack: core::ptr::null_mut(),
        stack_size: 0,
        killable: false,
        stop: false,
        detached: false,
        cpu_ticks: 0,
        window_ticks: 0,
        cpu_percent: 0,
        progress: 0,
        started: 0,
        result: None,
        note: StrBuf::new(),
        user: false,
        cr3: 0,
        low: 0,
        space: None,
        cred: Cred::ROOT,
        process: 0,
        fs_base: 0,
        clear_tid: 0,
        caged: false,
        signal: false,
        futex_woken: false,
        group_end: None,
        on_core: false,
        nice: 0,
        spent: 0,
        used: 0,
        waits_for: 0,
        realtime: false,
        urgent: false,
        user_context: unsafe { core::mem::zeroed() },
    };
}

// ข้อมูลของแต่ละคอร์
#[derive(Clone, Copy)]
struct Core {
    online: bool,
    current: usize, // กำลังทำช่องไหน
    apic_id: u32,   // ที่อยู่สำหรับส่งสัญญาณหา
    since: u64,     // TSC ตอนเริ่มนับเวลาให้งานปัจจุบัน
    kicked: bool,   // ส่งสัญญาณปลุกไปแล้ว ยังไม่ตื่น (ไม่ต้องส่งซ้ำ)
}

struct Scheduler {
    slots: &'static mut [Slot], // SLOTS ช่อง จองจาก heap ใน init (เป็น static ตรง ๆ จะทำให้ไฟล์เคอร์เนลโตขึ้นหลาย MB)
    top: usize, // ช่องตั้งแต่ตรงนี้ไปว่างหมด: เลือกงานไม่ต้องไล่ดูพันช่องตอนมีงานไม่กี่สิบ
    cores: [Core; MAX_CPUS],
    turn: usize, // การวนรอบ (take_turn) ถึงช่องไหนแล้ว
    floor: u64,  // งานที่ถูกหยิบล่าสุดใช้เวลาไปเท่าไร: คนที่หลับมานานได้สิทธิ์คืนไม่เกินนี้ - ทุนเล็กน้อย
    tick_tsc: u64,
    per_tick: u64,   // หนึ่ง tick ยาวกี่รอบ TSC
    foreground: u32, // โปรแกรมของหน้าต่างที่ใช้อยู่ (0 = ไม่มี)
    next_id: u32,
    running: bool,
    window_start: u64,
    switches: u64, // สลับงานไปแล้วกี่ครั้ง
}

static mut SCHEDULER: Scheduler = Scheduler {
    slots: &mut [],
    top: 1,
    cores: [Core { online: false, current: 0, apic_id: 0, since: 0, kicked: false }; MAX_CPUS],
    turn: 0,
    floor: 0,
    tick_tsc: 0,
    per_tick: 0,
    foreground: 0,
    next_id: 0,
    running: false,
    window_start: 0,
    switches: 0,
};

// กุญแจของตารางงาน: 0 = ว่าง, อื่น ๆ = หมายเลขคอร์ที่ถือ + 1 ใช้ได้เฉพาะตอนปิด interrupt แล้ว
// (ไม่ใช้ SpinLock เพราะตัวนั้นยก CPU ให้งานอื่นระหว่างรอ ซึ่งต้องใช้ตารางงานเอง)
static TABLE_LOCK: AtomicU32 = AtomicU32::new(0);
static CORES: AtomicUsize = AtomicUsize::new(1); // จำนวนคอร์ที่ทำงานอยู่

fn lock_table() {
    let me = cpu_id() as u32 + 1;
    while TABLE_LOCK.compare_exchange_weak(0, me, Ordering::Acquire, Ordering::Relaxed).is_err() {
        while TABLE_LOCK.load(Ordering::Relaxed) != 0 {
            core::hint::spin_loop();
        }
    }
}

fn unlock_table() {
    TABLE_LOCK.store(0, Ordering::Release);
}

// exception/panic อาจเกิดขณะคอร์นี้ถือกุญแจอยู่เอง: โค้ดเดิมจะไม่กลับมาปล่อยแล้ว ถือต่อได้เลย
fn lock_table_after_crash() {
    if TABLE_LOCK.load(Ordering::Relaxed) != cpu_id() as u32 + 1 {
        lock_table();
    }
}

fn interrupts_off() -> bool {
    let flags: u64;
    // pushfq; pop = อ่าน RFLAGS (บิต 9 = interrupt เปิดอยู่ไหม) แล้ว cli ปิด
    unsafe { asm!("pushfq", "pop {}", "cli", out(reg) flags) };
    flags & (1 << 9) != 0
}

fn interrupts_restore(were_on: bool) {
    if were_on {
        unsafe { asm!("sti", options(nomem, nostack)) };
    }
}

pub fn cores() -> usize {
    CORES.load(Ordering::Relaxed)
}

// แตะตารางงานคนเดียว แล้วคืนสถานะ interrupt เดิม (ถ้าเดิมปิดอยู่ก็ยังปิด)
// FnOnce(&mut Scheduler) -> R = รับ closure ที่ได้ยืมตารางงานไปแก้ แล้วคืนค่าอะไรก็ได้ (R)
fn with<R>(f: impl FnOnce(&mut Scheduler) -> R) -> R {
    let on = interrupts_off();
    lock_table();
    let result = f(unsafe { &mut *(&raw mut SCHEDULER) });
    unlock_table();
    interrupts_restore(on);
    result
}

// แบบเดียวกัน แต่ถ้า closure คืน true (เปลี่ยนสถานะตัวเองเป็นหลับ/จบแล้ว) ให้ยก CPU ทันที กลับมาตอนตื่น
// ระหว่างปล่อยกุญแจกับยก CPU คอร์อื่นอาจปลุกเราแล้ว ไม่เป็นไร: on_core ยังติดอยู่ ไม่มีใครหยิบเราไปทำซ้อน
fn block(f: impl FnOnce(&mut Scheduler) -> bool) {
    let on = interrupts_off();
    lock_table();
    let sleep = f(unsafe { &mut *(&raw mut SCHEDULER) });
    unlock_table();
    if sleep {
        yield_inside();
    }
    interrupts_restore(on);
}

fn set_name(name: &mut StrBuf<24>, text: &str) {
    *name = StrBuf::new();
    name.push_str(text);
}

// เริ่มระบบหลายงาน: โค้ดที่กำลังรันอยู่ (kernel_main → desktop) กลายเป็นงาน 0
// สถานะของมันยังไม่ต้องเก็บ จะถูกเก็บเองตอนสลับครั้งแรก
// ตารางหน้าของเคอร์เนล (จาก boot.s) งานธรรมดาทุกงานใช้ตารางนี้
static KERNEL_CR3: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

fn read_cr3() -> u64 {
    let value: u64;
    unsafe { asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags)) };
    value
}

pub fn kernel_cr3() -> u64 {
    KERNEL_CR3.load(core::sync::atomic::Ordering::Relaxed)
}

pub fn init() {
    KERNEL_CR3.store(read_cr3(), core::sync::atomic::Ordering::Relaxed);
    let idle_stack = alloc_stack();
    let mut slots: Vec<Slot> = Vec::with_capacity(SLOTS);
    slots.resize_with(SLOTS, || Slot::EMPTY);
    let slots = slots.leak(); // leak = ไม่คืนหน่วยความจำนี้อีกเลย จึงได้ &'static mut (อยู่ตลอดอายุของ OS)
    let now = crate::pic::ticks();
    with(|s| {
        s.slots = slots;
        let desktop = &mut s.slots[DESKTOP];
        desktop.id = 0;
        set_name(&mut desktop.name, "desktop");
        desktop.state = State::Ready;
        desktop.started = now;
        desktop.on_core = true;
        let idle = &mut s.slots[IDLE];
        idle.id = IDLE_ID;
        set_name(&mut idle.name, "idle");
        idle.state = State::Ready;
        idle.stack = idle_stack;
        idle.stack_size = STACK_SIZE;
        idle.started = now;
        idle.context = new_context(idle_entry as *const () as u64, idle_stack, 0);
        s.next_id = 2;
        s.cores[0] = Core { online: true, current: DESKTOP, apic_id: 0, since: tsc(), kicked: false };
        s.window_start = now;
        s.running = true;
    });
}

// ทุก stack จบตรงที่อยู่ที่หาร 512 KiB ลงตัว ไม่ว่าจะยาวเท่าไร: จาก rsp ตรงไหนก็หายอด stack ได้ (ดู stack_word)
// หน้าล่างสุดเป็นหน้ากันชน ใช้ได้จริงจึงน้อยกว่า size หนึ่งหน้า
fn try_stack(size: usize) -> Option<*mut u8> {
    let stack = crate::heap::tail_block(STACK_SIZE, size)?;
    unsafe { (stack.add(size - 8) as *mut u64).write_volatile(0) };
    crate::paging::set_guard(stack as u64, true);
    Some(stack)
}

// หน้าต่าง 512 KiB ที่ stack นี้อยู่ (ใช้เทียบว่าเป็น stack เดียวกัน)
fn window(address: u64) -> u64 {
    address & !(STACK_SIZE as u64 - 1)
}

// ช่องเลขบนยอด stack ของงานที่กำลังทำ: ของส่วนตัวของงานที่หาได้จาก rsp โดยไม่ต้องล็อกตารางงาน
// ใช้ได้เฉพาะงานที่ stack มาจาก try_stack (ทุกงานยกเว้น desktop) ในโค้ดปกติ ไม่ใช่ใน interrupt
pub fn stack_word() -> *mut u64 {
    let rsp: usize;
    unsafe { asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags)) };
    ((rsp | (STACK_SIZE - 1)) - 7) as *mut u64
}

fn alloc_stack() -> *mut u8 {
    try_stack(STACK_SIZE).expect("out of memory for a task stack")
}

fn free_stack(stack: *mut u8, size: usize) {
    crate::paging::set_guard(stack as u64, false); // heap จะเขียนลงหน้านี้
    unsafe { alloc::alloc::dealloc(stack, Layout::from_size_align_unchecked(size, 4096)) };
}

// สร้างสถานะเริ่มต้นให้งานใหม่ เหมือนงานนั้นเพิ่งถูก interrupt ตรงบรรทัดแรกของ entry
// พอ scheduler "กลับ" เข้างานนี้ด้วย iretq ก็จะเริ่มรันที่ entry ด้วย stack ของมันเอง
fn new_context(entry: u64, stack: *mut u8, argument: u64) -> Context {
    let mut context: Context = unsafe { core::mem::zeroed() };
    context.fx = crate::avx::clean();
    let frame = &mut context.frame;
    frame.rip = entry;
    frame.cs = crate::gdt::CODE_SELECTOR as u64;
    frame.rflags = 0x202; // บิต 9 = เปิด interrupt (บิต 1 ต้องเป็น 1 เสมอ)
    // ตอนเข้าฟังก์ชัน ABI ต้องการ rsp + 8 หาร 16 ลงตัว (เหมือนเพิ่งถูก call ซึ่งดัน return address 8 ไบต์)
    // และ 8 ไบต์บนสุดเป็นของ stack_word
    frame.rsp = stack as u64 + STACK_SIZE as u64 - 24;
    frame.ss = 0;
    frame.rdi = argument; // พารามิเตอร์ตัวแรกของฟังก์ชันไปทาง rdi
    context
}

// ---------- คอร์เพิ่ม (smp.rs) ----------

pub fn set_apic_id(cpu: usize, id: u32) {
    with(|s| s.cores[cpu].apic_id = id);
}

// คอร์ใหม่เข้าร่วม: โค้ดที่กำลังรันอยู่กลายเป็นงาน idle ของคอร์นี้ (interrupt ยังปิดอยู่)
pub fn join(cpu: usize) {
    let now = crate::pic::ticks();
    with(|s| {
        let slot = &mut s.slots[IDLE + cpu];
        slot.id = IDLE_ID;
        set_name(&mut slot.name, "idle");
        slot.state = State::Ready;
        slot.started = now;
        slot.on_core = true;
        s.cores[cpu].current = IDLE + cpu;
        s.cores[cpu].since = tsc();
        s.cores[cpu].online = true;
    });
    CORES.fetch_add(1, Ordering::Relaxed);
}

pub fn idle_forever() -> ! {
    idle_entry()
}

// % การใช้งานของแต่ละคอร์ในวินาทีที่แล้ว
pub fn core_load() -> Vec<u32> {
    let mut list = Vec::with_capacity(MAX_CPUS);
    with(|s| {
        for cpu in (0..MAX_CPUS).filter(|&c| s.cores[c].online) {
            list.push(100u32.saturating_sub(s.slots[IDLE + cpu].cpu_percent));
        }
    });
    list
}

impl Scheduler {
    // ช่องว่างช่องแรก (นับเป็นช่องที่ใช้แล้วทันที)
    fn free_slot(&mut self) -> Option<usize> {
        let free = self.slots[..MAX_TASKS].iter().position(|slot| slot.state == State::Free)?;
        self.top = self.top.max(free + 1);
        Some(free)
    }

    // ช่องที่คอร์นี้กำลังทำ (เรียกได้เฉพาะใน with/block หรือใน interrupt)
    fn current(&self) -> usize {
        self.cores[cpu_id()].current
    }

    // มีงานพร้อมเพิ่ม n งาน: ปลุกคอร์ที่ว่างให้มาหยิบทันที ไม่ต้องรอ timer ของมัน (ช้าได้ถึง 10 ms)
    // ไม่มีคอร์ว่างเลย: ให้คอร์ที่งานของมันใช้เวลาไปมากที่สุดเลือกใหม่ (ถ้างานใหม่ไม่ได้มีสิทธิ์กว่าจริง มันทำงานเดิมต่อ)
    fn kick(&mut self, n: usize) {
        if self.kick_idle(n) == 0 || self.per_tick == 0 {
            return;
        }
        let me = cpu_id();
        let busy = (0..MAX_CPUS).filter(|&c| c != me && self.cores[c].online && !self.cores[c].kicked).filter(|&c| {
            let i = self.cores[c].current;
            i != DESKTOP && i < MAX_TASKS && !self.slots[i].urgent && !self.slots[i].realtime
        });
        if let Some(c) = busy.max_by_key(|&c| self.slots[self.cores[c].current].used) {
            self.cores[c].kicked = true;
            crate::apic::kick(self.cores[c].apic_id);
        }
    }

    // น้ำหนักของงาน: nice ห่างกันหนึ่งขั้น = ได้ CPU ต่างกันราว 1.25 เท่า (สูตรเดียวกับ Linux) nice 0 = 1024
    fn weight(&self, i: usize) -> u64 {
        const WEIGHTS: [u64; 40] = {
            let mut w = [1024u64 << 10; 40]; // << 10 = เก็บเศษไว้ระหว่างคูณ
            let mut i = 21;
            while i < 40 {
                w[i] = w[i - 1] * 4 / 5;
                i += 1;
            }
            let mut i = 19;
            loop {
                w[i] = w[i + 1] * 5 / 4;
                if i == 0 {
                    break;
                }
                i -= 1;
            }
            let mut i = 0;
            while i < 40 {
                w[i] >>= 10;
                i += 1;
            }
            w
        };
        let slot = &self.slots[i];
        // desktop และโปรแกรมที่ผู้ใช้กำลังใช้อยู่ได้มากกว่าคนอื่นราว 3 และ 2.4 เท่า
        let nice = if i == DESKTOP { -5 } else { slot.nice as i32 - 4 * (slot.process != 0 && slot.process == self.foreground) as i32 };
        WEIGHTS[(nice + 20).clamp(0, 39) as usize]
    }

    // เวลาที่ใช้ไป ตามที่ใช้เทียบกันจริง: หลับมานานแค่ไหนก็ได้เปรียบคนอื่นไม่เกิน 2 tick (ไม่งั้นตื่นมาแล้วยึด CPU ยาว)
    fn used(&self, i: usize) -> u64 {
        self.slots[i].used.max(self.floor.saturating_sub(2 * self.per_tick))
    }

    // ปลุกคอร์ที่ว่าง คืนจำนวนงานที่ยังไม่มีคอร์
    fn kick_idle(&mut self, n: usize) -> usize {
        if cores() == 1 {
            return 0;
        }
        let me = cpu_id();
        let mut left = n;
        for cpu in 0..MAX_CPUS {
            if left == 0 {
                break;
            }
            let core = &mut self.cores[cpu];
            if core.online && cpu != me && !core.kicked && core.current == IDLE + cpu {
                core.kicked = true;
                left -= 1;
                crate::apic::kick(core.apic_id);
            }
        }
        left
    }
}

// งานที่ทำเมื่อไม่มีใครพร้อม: หลับรอ interrupt ไปเรื่อย ๆ
extern "C" fn idle_entry() -> ! {
    loop {
        unsafe { asm!("sti", "hlt", options(nomem, nostack)) };
    }
}

// type alias: งานคือ closure ที่ทำครั้งเดียวแล้วคืนข้อความผลลัพธ์
// dyn = "type อะไรก็ได้ที่ทำแบบนี้ได้" (ขนาดไม่รู้ล่วงหน้า จึงต้องอยู่ใน Box บน heap)
// Send = ส่งข้ามไปทำในงานอื่นได้อย่างปลอดภัย
type Job = Box<dyn FnOnce() -> String + Send>;

// สร้างงานใหม่ คืนหมายเลขงาน (pid) หรือ None ถ้าตารางเต็ม
pub fn spawn(name: &str, killable: bool, job: impl FnOnce() -> String + Send + 'static) -> Option<u32> {
    // ขอ heap ให้หมดก่อน (ห้ามขอระหว่างปิด interrupt)
    let stack = alloc_stack();
    let boxed: Box<Job> = Box::new(Box::new(job));
    // into_raw = เปลี่ยน Box เป็น pointer ธรรมดา (Rust เลิกดูแล) ส่งผ่านรีจิสเตอร์ rdi ให้งานใหม่
    let argument = Box::into_raw(boxed);
    let context = new_context(task_entry as *const () as u64, stack, argument as u64);
    let now = crate::pic::ticks();
    let id = with(|s| {
        let free = s.free_slot()?; // ? = ไม่มีช่องว่างก็คืน None
        let id = s.next_id;
        s.next_id += 1;
        let cred = s.slots[s.current()].cred; // งานใหม่ทำในนามของคนที่สร้างมัน
        let (nice, used) = (s.slots[s.current()].nice, s.floor);
        let slot = &mut s.slots[free];
        (slot.nice, slot.used, slot.spent, slot.waits_for) = (nice, used, 0, 0);
        slot.id = id;
        slot.cred = cred;
        set_name(&mut slot.name, name);
        slot.state = State::Ready;
        slot.context = context;
        (slot.stack, slot.stack_size) = (stack, STACK_SIZE);
        slot.killable = killable;
        slot.realtime = false;
        slot.urgent = false;
        slot.stop = false;
        slot.detached = false;
        slot.cpu_ticks = 0;
        slot.window_ticks = 0;
        slot.cpu_percent = 0;
        slot.progress = 0;
        slot.started = now;
        slot.note = StrBuf::new();
        slot.user = false;
        (slot.cr3, slot.low) = (0, 0);
        slot.process = 0;
        slot.fs_base = 0;
        slot.clear_tid = 0;
        slot.group_end = None;
        s.kick(1);
        Some(id)
    });
    if id.is_none() {
        // ตารางเต็ม: คืนของที่ขอมา (from_raw = เอา pointer กลับมาเป็น Box ให้ Rust คืนหน่วยความจำ)
        drop(unsafe { Box::from_raw(argument) });
        free_stack(stack, STACK_SIZE);
    }
    id
}

// งานใหม่ทุกตัวเริ่มที่นี่ (stack ของมันเอง, interrupt เปิดอยู่)
extern "C" fn task_entry(argument: *mut Job) -> ! {
    let job = unsafe { Box::from_raw(argument) };
    let result = job(); // ทำงานจริง
    finish(Exit::Finished, Some(result));
}

// จบงานปัจจุบัน แล้วยก CPU ให้คนอื่น (จะไม่กลับมาอีก)
// จบงานปัจจุบันทันที (โปรแกรมผู้ใช้เรียกผ่าน system call exit)
pub fn end(exit: Exit, result: Option<String>) -> ! {
    finish(exit, result)
}

// ---------- ทำในนามของใคร ----------

// Cred ของงานที่กำลังทำ (ก่อนเริ่มระบบงาน = เคอร์เนลเอง = root)
pub fn cred() -> Cred {
    with(|s| if s.running { s.slots[s.current()].cred } else { Cred::ROOT })
}

pub fn set_cred(cred: Cred) -> Cred {
    with(|s| {
        if !s.running {
            return Cred::ROOT;
        }
        let me = s.current();
        core::mem::replace(&mut s.slots[me].cred, cred)
    })
}

// เจ้าของงาน (ใช้ตัดสินว่า kill ได้ไหม)
pub fn owner(id: u32) -> Option<u32> {
    with(|s| s.slots.iter().find(|t| t.state != State::Free && t.id == id).map(|t| t.cred.uid))
}

// เปลี่ยนเป็นคนอื่นชั่วคราว พอตัวแปรนี้หมดอายุ (จบบล็อก) กลับเป็นคนเดิมเอง: let _root = AsUser::root();
pub struct AsUser(Cred);

impl AsUser {
    pub fn new(cred: Cred) -> AsUser {
        AsUser(set_cred(cred))
    }

    pub fn root() -> AsUser {
        AsUser::new(Cred::ROOT)
    }
}

impl Drop for AsUser {
    fn drop(&mut self) {
        set_cred(self.0);
    }
}

// โปรแกรมที่เรียกอยู่เปลี่ยนตัวตน (setuid): ทุก thread เปลี่ยนด้วยกัน
pub fn set_process_cred(cred: Cred) {
    with(|s| {
        let process = s.slots[s.current()].process;
        for slot in s.slots[..].iter_mut().filter(|t| t.process == process && process != 0) {
            slot.cred = cred;
        }
    });
}

// โปรแกรมปัจจุบัน (ทุก thread) เข้าไปอยู่ในกรงแล้ว ออกไม่ได้
pub fn set_caged() {
    with(|s| {
        let process = s.slots[s.current()].process;
        s.slots.iter_mut().filter(|t| t.process == process && process != 0).for_each(|t| t.caged = true);
    });
}

pub fn caged() -> bool {
    with(|s| s.slots[s.current()].caged)
}

// เปลี่ยนรากของระบบไฟล์ของโปรแกรมนี้ (chroot)
pub fn set_root(process: u32, root: u8) {
    with(|s| s.slots.iter_mut().filter(|t| t.process == process && process != 0).for_each(|t| t.cred.root = root));
}

pub fn current_id() -> u32 {
    with(|s| s.slots[s.current()].id)
}

// งานที่ CPU กำลังทำเป็นโปรแกรม user ไหม (ใช้ใน interrupt ได้: ไม่แตะ heap)
pub fn current_is_user() -> bool {
    with(|s| s.running && s.slots[s.current()].user)
}

// งานนี้กลายเป็นโปรแกรมผู้ใช้: จำ address space ไว้ ตั้งแต่นี้ scheduler สลับ CR3 ให้ทุกครั้งที่สลับมางานนี้
pub fn become_user(space: Arc<crate::vm::Space>) {
    with(|s| {
        let slot = { let me = s.current(); &mut s.slots[me] };
        (slot.cr3, slot.low) = (space.cr3, space.low);
        crate::interrupts::set_tables(space.low, space.cr3);
        slot.space = Some(space); // ย้าย (move) เข้าช่อง ไม่ได้ขอ heap ใหม่
        slot.user = true;
        slot.process = slot.id;
    });
}

// หมายเลขโปรแกรม (pid) ของงานที่กำลังทำ: ทุก thread ของโปรแกรมเดียวกันได้เลขเดียวกัน
pub fn current_process() -> u32 {
    with(|s| s.slots[s.current()].process)
}

// หน่วยความจำของโปรแกรมที่กำลังทำ (Arc::clone = เพิ่มตัวนับผู้ใช้ ไม่ได้ก๊อปหน่วยความจำ)
pub fn current_space() -> Option<Arc<crate::vm::Space>> {
    with(|s| s.slots[s.current()].space.clone())
}

// ---------- thread ของโปรแกรมผู้ใช้ ----------

pub struct NewThread {
    pub entry: u64,     // ฟังก์ชันแรกใน ring 3
    pub stack: u64,     // rsp เริ่มต้น
    pub argument: u64,  // ไปทาง rdi
    pub fs_base: u64,   // TLS
    pub clear_tid: u64, // ดูที่ Slot
}

#[derive(Debug, PartialEq, Eq)]
pub enum ThreadError {
    Full,     // thread หรือช่องงานเต็ม
    NoMemory,
}

// สร้าง thread ใหม่ในโปรแกรมเดียวกับงานที่กำลังทำ คืนหมายเลข thread
pub fn spawn_thread(new: NewThread) -> Result<u32, ThreadError> {
    // สถานะเริ่มต้น = เหมือนถูก interrupt ตอนกำลังจะทำคำสั่งแรกใน ring 3 (scheduler พาเข้า ring 3 ด้วย iretq เอง)
    let mut context: Context = unsafe { core::mem::zeroed() };
    context.fx = crate::avx::clean();
    context.frame.rip = new.entry;
    context.frame.rflags = 0x202;
    context.frame.rsp = new.stack;
    context.frame.rdi = new.argument;
    clone_thread(context, new.fs_base, new.clear_tid, [0; 2], |id| id)
}

// thread ใหม่ที่เริ่มจากรีจิสเตอร์ชุดนี้ (clone ของ Linux: เหมือนคนสร้างทุกอย่าง ยกเว้น rax กับ stack)
// write_id = ที่อยู่ในโปรแกรมที่ต้องเขียนหมายเลข thread ลงไป "ก่อน" มันเริ่มทำงาน (0 = ไม่ต้อง) ผู้เรียกตรวจที่อยู่แล้ว
// name = หมายเลขนี้ที่โปรแกรมเองเห็น (ในกรงมีเลขชุดของตัวเอง)
pub fn clone_thread(mut context: Context, fs_base: u64, clear_tid: u64, write_id: [u64; 2], name: impl FnOnce(u32) -> u32) -> Result<u32, ThreadError> {
    // thread ที่จบแล้วยังกินช่องจนกว่าจะมีคนล้าง โปรแกรมที่สร้าง thread รัว ๆ รอ desktop ล้างให้ไม่ทัน
    reap();
    if crate::heap::free_bytes() < crate::process::KERNEL_RESERVE + USER_STACK {
        return Err(ThreadError::NoMemory);
    }
    let stack = try_stack(USER_STACK).ok_or(ThreadError::NoMemory)?;
    context.frame.cs = crate::gdt::USER_CODE_SELECTOR as u64;
    context.frame.ss = crate::gdt::USER_DATA_SELECTOR as u64;
    let now = crate::pic::ticks();
    let id = with(|s| {
        let (process, cr3, low, title, stop, caged) = {
            let me = &s.slots[s.current()];
            (me.process, me.cr3, me.low, me.name, me.stop, me.caged)
        };
        let alive = s.slots.iter().filter(|t| t.process == process && !matches!(t.state, State::Free | State::Done(_))).count();
        if stop || alive >= MAX_THREADS {
            return None;
        }
        let free = s.free_slot()?;
        let space = s.slots[s.current()].space.clone();
        let cred = s.slots[s.current()].cred;
        let id = s.next_id;
        s.next_id += 1;
        let (nice, used) = (s.slots[s.current()].nice, s.floor);
        let slot = &mut s.slots[free];
        (slot.nice, slot.used, slot.spent, slot.waits_for) = (nice, used, 0, 0);
        slot.id = id;
        slot.cred = cred;
        slot.name = title;
        slot.caged = caged;
        slot.state = State::Parked; // ยังไม่ให้เริ่ม: ต้องเขียนหมายเลขลงโปรแกรมก่อน
        slot.context = context;
        (slot.stack, slot.stack_size) = (stack, USER_STACK);
        slot.killable = true;
        slot.realtime = false;
        slot.urgent = false;
        slot.stop = false;
        slot.detached = true; // ไม่มีใครเรียก collect: คนรอใช้ futex ที่ clear_tid แทน
        slot.cpu_ticks = 0;
        slot.window_ticks = 0;
        slot.cpu_percent = 0;
        slot.progress = 0;
        slot.started = now;
        slot.note = StrBuf::new();
        slot.user = true;
        (slot.cr3, slot.low) = (cr3, low);
        slot.space = space;
        slot.process = process;
        slot.fs_base = fs_base;
        slot.clear_tid = clear_tid;
        slot.signal = false;
        slot.group_end = None;
        Some(id)
    });
    if let Some(id) = id {
        let seen = name(id);
        write_id.into_iter().filter(|&a| a != 0).for_each(|a| { crate::vm::poke(a, seen); });
        unpark(&[id]);
    }
    if id.is_none() {
        free_stack(stack, USER_STACK);
    }
    id.ok_or(ThreadError::Full)
}

// โปรแกรมใหม่ที่เริ่มจากสถานะที่ให้มา (fork ของ Linux): มีหน่วยความจำและหมายเลขของตัวเอง ไม่ใช่ thread
// id จาก reserve_id
// caged = เกิดมาในกรงใหม่ (ถ้าแม่อยู่ในกรง ลูกอยู่ด้วยเสมอ)
pub fn spawn_process(id: u32, mut context: Context, space: Arc<crate::vm::Space>, fs_base: u64, caged: bool) -> Result<(), ThreadError> {
    if crate::heap::free_bytes() < crate::process::KERNEL_RESERVE + USER_STACK {
        return Err(ThreadError::NoMemory);
    }
    let stack = try_stack(USER_STACK).ok_or(ThreadError::NoMemory)?;
    context.frame.cs = crate::gdt::USER_CODE_SELECTOR as u64;
    context.frame.ss = crate::gdt::USER_DATA_SELECTOR as u64;
    let now = crate::pic::ticks();
    let (cr3, low) = (space.cr3, space.low);
    let mut space = Some(space);
    let done = with(|s| {
        let me = s.current();
        if s.slots[me].stop {
            return None;
        }
        let free = s.free_slot()?;
        let (name, cred) = (s.slots[me].name, s.slots[me].cred);
        let caged = caged || s.slots[me].caged;
        let (nice, used) = (s.slots[s.current()].nice, s.floor);
        let slot = &mut s.slots[free];
        (slot.nice, slot.used, slot.spent, slot.waits_for) = (nice, used, 0, 0);
        slot.id = id;
        slot.process = id;
        slot.cred = cred;
        slot.name = name;
        slot.caged = caged;
        slot.context = context;
        (slot.stack, slot.stack_size) = (stack, USER_STACK);
        slot.killable = true;
        slot.realtime = false;
        slot.urgent = false;
        slot.stop = false;
        slot.detached = true; // ผลส่งให้แม่ผ่าน linux.rs (wait4)
        slot.cpu_ticks = 0;
        slot.window_ticks = 0;
        slot.cpu_percent = 0;
        slot.progress = 0;
        slot.started = now;
        slot.note = StrBuf::new();
        slot.user = true;
        (slot.cr3, slot.low) = (cr3, low);
        slot.space = space.take();
        slot.fs_base = fs_base;
        slot.clear_tid = 0;
        slot.signal = false;
        slot.group_end = None;
        slot.state = State::Ready;
        s.kick(1);
        Some(())
    });
    if done.is_none() {
        free_stack(stack, USER_STACK);
    }
    done.ok_or(ThreadError::Full)
}

// exec: โปรแกรมนี้เปลี่ยนไปใช้หน่วยความจำชุดใหม่ คืนชุดเก่าให้คนเรียกทิ้งเอง (ห้ามคืน heap ขณะถือตารางงาน)
pub fn swap_space(new: Arc<crate::vm::Space>) -> Option<Arc<crate::vm::Space>> {
    with(|s| {
        let me = s.current();
        let slot = &mut s.slots[me];
        (slot.cr3, slot.low) = (new.cr3, new.low);
        crate::interrupts::set_tables(new.low, new.cr3);
        slot.fs_base = 0;
        slot.clear_tid = 0; // ที่อยู่ในโปรแกรมเก่า
        load_fs_base(0);
        // เคอร์เนล map เหมือนกันทั้งสองชุด จึงสลับตรงนี้แล้วทำต่อได้
        unsafe { asm!("mov cr3, {}", in(reg) new.cr3, options(nostack, preserves_flags)) };
        slot.space.replace(new)
    })
}

pub fn fs_base() -> u64 {
    with(|s| s.slots[s.current()].fs_base)
}

pub fn rename(name: &str) {
    let mut short = StrBuf::new();
    for c in name.chars() {
        if !short.push(c) {
            break;
        }
    }
    with(|s| {
        let me = s.current();
        s.slots[me].name = short;
    });
}

// จองหมายเลขให้โปรแกรมที่กำลังจะสร้าง
pub fn reserve_id() -> u32 {
    with(|s| {
        s.next_id += 1;
        s.next_id - 1
    })
}

// ชื่อของงานที่เรียกอยู่
pub fn name() -> String {
    let name = with(|s| s.slots[s.current()].name);
    String::from(name.as_str())
}

pub fn current_core() -> usize {
    with(|_| cpu_id())
}

// เวลา CPU ที่โปรแกรมนี้ใช้ไป รวมทุก thread (นาโนวินาที)
pub fn cpu_time(process: u32) -> u64 {
    crate::pic::cycles_to_nanoseconds(with(|s| {
        let me = s.current();
        let running = tsc().wrapping_sub(s.cores[cpu_id()].since);
        s.slots[..s.top].iter().filter(|t| t.process == process && t.state != State::Free).map(|t| t.spent).sum::<u64>() + if s.slots[me].process == process { running } else { 0 }
    }))
}

// thread ตัวนี้: (ชื่อ, สถานะ, เวลา CPU เป็นนาโนวินาที) สำหรับ /proc/PID/task/TID
pub fn thread_info(id: u32) -> Option<(StrBuf<24>, State, u64)> {
    with(|s| {
        let me = s.current();
        let running = tsc().wrapping_sub(s.cores[cpu_id()].since);
        let at = s.slots[..s.top].iter().position(|t| t.id == id && t.state != State::Free)?;
        let t = &s.slots[at];
        Some((t.name, t.state, t.spent + if at == me { running } else { 0 }))
    })
    .map(|(name, state, spent)| (name, state, crate::pic::cycles_to_nanoseconds(spent)))
}

// ของ thread ที่เรียกอยู่ตัวเดียว
pub fn thread_time() -> u64 {
    crate::pic::cycles_to_nanoseconds(with(|s| s.slots[s.current()].spent + tsc().wrapping_sub(s.cores[cpu_id()].since)))
}

// งานนี้ยังทำอยู่ไหม (จบแล้วหรือไม่มี = false)
pub fn alive(id: u32) -> bool {
    with(|s| s.slots.iter().any(|t| t.id == id && !matches!(t.state, State::Free | State::Done(_))))
}

// โปรแกรมนี้จบแล้ว: คืนหน่วยความจำและไฟล์ที่มัน mmap ไว้ก่อนไปต่อ (แม่ที่ wait เสร็จคาดว่าของลูกคืนหมดแล้ว)
// มันอาจยังสลับออกจากคอร์ของมันไม่เสร็จ จึงรอสั้น ๆ
pub fn clear_away(process: u32) {
    for _ in 0..20 {
        reap();
        if !with(|s| s.slots.iter().any(|t| t.process == process && t.state != State::Free && t.space.is_some())) {
            break;
        }
        sleep(1);
    }
}

// ---------- รอเหตุการณ์ ----------
// ใช้กับสิ่งที่ "ใครก็ทำให้เกิดได้": ท่อมีข้อมูล, ลูกจบ, มีคนกดแป้น คนรอจำเลขนับไว้ก่อนเช็กเงื่อนไข
// ถ้าเลขเปลี่ยนระหว่างนั้นจะไม่หลับ จึงไม่มีทางพลาดเหตุการณ์
//
// กระดิ่ง 256 ใบ: ของที่ใช้บ่อย (ท่อ, unix socket, eventfd, นาฬิกา) มีใบของตัวเอง เลือกจากที่อยู่ของมัน คนรอบอกว่ารอใบไหนบ้าง
// จึงปลุกเฉพาะคนที่เกี่ยว (บังเอิญได้ใบซ้ำกัน = ตื่นมาดูแล้วหลับต่อ ไม่ผิด) เดิมมีใบเดียวทั้งเครื่อง: Chromium ที่มีร้อย thread
// ส่งข้อความหากันทีหนึ่ง ทุก thread ตื่นหมด  เรื่องที่นาน ๆ เกิดที (ลูกจบ, signal, เทอร์มินัล) ใช้ notify_event = ปลุกทุกคน
pub type Bells = [u64; 4];
const EVERY: Bells = [u64::MAX; 4];
pub const NET: Bells = [1, 0, 0, 0]; // การ์ดเน็ต
pub const DESK: Bells = [2, 0, 0, 0]; // desktop มีเรื่องให้งาน wayland
pub const RARE: Bells = [4, 0, 0, 0]; // รอเรื่องที่ประกาศด้วย notify_event เท่านั้น
pub const SOUND: Bells = [8, 0, 0, 0]; // ตัวผสมเสียงเพิ่งหยิบเสียงไป: สายของโปรแกรมมีที่ว่าง

// กระดิ่งของสิ่งนี้ part = คนละเรื่องของสิ่งเดียวกัน (0 = มีของมา, 1 = มีที่ว่าง)
pub fn bell<T: ?Sized>(owner: *const T, part: u64) -> Bells {
    let n = 4 + ((owner as *const u8 as u64 >> 3) + part).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(16) % 252;
    let mut bells = [0; 4];
    bells[n as usize / 64] = 1 << (n % 64);
    bells
}

pub fn both(a: Bells, b: Bells) -> Bells {
    [a[0] | b[0], a[1] | b[1], a[2] | b[2], a[3] | b[3]]
}

static EVENTS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static EVENT_SLEEPERS: crate::spin::SpinLock<alloc::vec::Vec<(u32, Bells)>> = crate::spin::SpinLock::new(alloc::vec::Vec::new());
// โปรแกรมจบไปแล้วกี่ตัว (linux.rs ดูว่าต้องเก็บกวาดไหม)
static ENDED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

pub fn ended_count() -> u64 {
    ENDED.load(Ordering::Acquire)
}

pub fn event_count() -> u64 {
    EVENTS.load(Ordering::Acquire)
}

pub fn wait_event(seen: u64, until: u64) {
    wait_on(seen, until, RARE);
}

pub fn wait_on(seen: u64, until: u64, bells: Bells) {
    let me = current_id();
    EVENT_SLEEPERS.lock().push((me, bells));
    // ตื่นเองเป็นระยะ เผื่อเหตุที่ไม่มีใครประกาศ (TCP หมดเวลา, โปรแกรมที่พัง)
    let most = if bells[0] & (NET[0] | RARE[0]) != 0 { 5 } else { crate::pic::TIMER_HZ };
    let wake = until.min(crate::pic::ticks() + most);
    block(|s| {
        let me = s.current();
        if s.slots[me].stop || EVENTS.load(Ordering::Acquire) != seen {
            return false;
        }
        s.slots[me].state = State::Sleeping(wake);
        true
    });
    EVENT_SLEEPERS.lock().retain(|&(id, _)| id != me);
}

pub fn notify_event() {
    ring(EVERY);
}

pub fn ring(bells: Bells) {
    EVENTS.fetch_add(1, Ordering::AcqRel);
    let ids: alloc::vec::Vec<u32> = {
        let mut sleepers = EVENT_SLEEPERS.lock();
        let hit = |b: &Bells| bells == EVERY || b.iter().zip(&bells).any(|(a, b)| a & b != 0);
        if !sleepers.iter().any(|(_, b)| hit(b)) {
            return;
        }
        let ids = sleepers.iter().filter(|(_, b)| hit(b)).map(|s| s.0).collect();
        sleepers.retain(|(_, b)| !hit(b));
        ids
    };
    with(|s| {
        let mut woken = 0;
        for slot in s.slots[..s.top].iter_mut() {
            if matches!(slot.state, State::Sleeping(_)) && ids.contains(&slot.id) {
                slot.state = State::Ready;
                woken += 1;
            }
        }
        s.kick(woken);
    });
}

// thread นี้จบ (โปรแกรมยังอยู่): บอกคนที่รอ join แล้วไม่กลับมาอีก
pub fn end_thread() -> ! {
    finish(Exit::Finished, None)
}

// ทั้งโปรแกรมจบด้วย exit(code) จาก thread ไหนก็ได้
pub fn end_process(code: i32) -> ! {
    with(|s| {
        let process = s.slots[s.current()].process;
        s.end_group(process, GroupEnd::Code(code));
    });
    finish(Exit::Finished, None)
}

// โปรแกรมที่ใช้หน่วยความจำมากที่สุด (pid, ชื่อ, หน้าใน RAM + swap)
pub fn biggest_program() -> Option<(u32, String, usize)> {
    let found = with(|s| {
        s.slots[..s.top].iter().filter(|t| t.user && t.id == t.process && !t.stop && !matches!(t.state, State::Free | State::Done(_)))
            .filter_map(|t| t.space.as_ref().map(|m| (t.process, t.name, m.pages.load(Ordering::Relaxed) + m.swapped.load(Ordering::Relaxed))))
            .max_by_key(|t| t.2)
    });
    found.map(|(pid, name, pages)| (pid, String::from(name.as_str()), pages))
}

// จำนวน thread ที่ยังไม่จบของโปรแกรมนี้
pub fn thread_count() -> usize {
    with(|s| {
        let process = s.slots[s.current()].process;
        s.slots.iter().filter(|t| t.process == process && !matches!(t.state, State::Free | State::Done(_))).count()
    })
}

// ที่อยู่ข้อมูลส่วนตัวของ thread: CPU บวกค่านี้ให้ทุกครั้งที่โปรแกรมอ่านหน่วยความจำผ่าน fs
// เก็บใน MSR (รีจิสเตอร์พิเศษ เขียนได้เฉพาะ ring 0) หมายเลข 0xC0000100
pub fn set_fs_base(address: u64) {
    with(|s| {
        let me = s.current();
        s.slots[me].fs_base = address;
        load_fs_base(address);
    });
}

// จบแล้วให้เขียน 0 ที่ไหน (set_tid_address ของ Linux) คืนค่าเดิม
pub fn set_clear_tid(address: u64) -> u64 {
    with(|s| {
        let me = s.current();
        core::mem::replace(&mut s.slots[me].clear_tid, address)
    })
}

// ---------- ล้าง TLB ทุกคอร์ ----------

static FLUSHED: [core::sync::atomic::AtomicU64; MAX_CPUS] = [const { core::sync::atomic::AtomicU64::new(0) }; MAX_CPUS];
static FLUSHING: crate::spin::SpinLock<()> = crate::spin::SpinLock::new(());

// เขียน CR3 ค่าเดิมทับ = CPU ลืมตารางหน้าที่จำไว้ทั้งหมด (เรียกใน interrupt FLUSH_VECTOR ได้)
pub fn flush_here() {
    unsafe { asm!("mov {0}, cr3", "mov cr3, {0}", out(reg) _, options(nostack, preserves_flags)) };
    FLUSHED[cpu_id()].fetch_add(1, Ordering::SeqCst);
}

// ตารางหน้า cr3 ถูกแก้แล้ว: ให้ทุกคอร์ที่ใช้มันอยู่ลืมของเก่า แล้วรอจนครบ
// คอร์ที่เพิ่งสลับมาใช้หลังจากนี้โหลด cr3 ใหม่เองอยู่แล้ว  ห้ามเรียกตอนปิด interrupt หรือถือตารางงาน
pub fn flush_everywhere(cr3: u64) {
    if cores() == 1 {
        return flush_here_if(cr3);
    }
    let _one = FLUSHING.lock(); // ทีละคน: ตัวนับของแต่ละคอร์จึงหมายถึงคำขอนี้แน่ ๆ
    let mut waiting = [None; MAX_CPUS];
    with(|s| {
        flush_here_if(cr3);
        let me = cpu_id();
        for cpu in (0..MAX_CPUS).filter(|&c| c != me) {
            let core = &s.cores[cpu];
            if core.online && s.slots[core.current].cr3 == cr3 {
                waiting[cpu] = Some(FLUSHED[cpu].load(Ordering::SeqCst));
                crate::apic::send_flush(core.apic_id);
            }
        }
    });
    let give_up = crate::pic::ticks() + crate::pic::TIMER_HZ;
    for (cpu, before) in waiting.into_iter().enumerate() {
        let Some(before) = before else { continue };
        while FLUSHED[cpu].load(Ordering::SeqCst) == before && crate::pic::ticks() < give_up {
            core::hint::spin_loop();
        }
    }
}

fn flush_here_if(cr3: u64) {
    if read_cr3() == cr3 {
        unsafe { asm!("mov cr3, {}", in(reg) cr3, options(nostack, preserves_flags)) };
    }
}

fn load_fs_base(address: u64) {
    unsafe {
        asm!("wrmsr", in("ecx") 0xC000_0100u32, in("eax") address as u32, in("edx") (address >> 32) as u32,
             options(nostack, preserves_flags))
    };
}

#[derive(PartialEq, Eq)]
pub enum FutexWait {
    Woken,
    Changed, // ค่าไม่ใช่ที่คาดไว้แล้ว ไม่ต้องหลับ
    TimedOut,
    Signal, // มี signal มาถึงโปรแกรม (อาจไม่ใช่ของ thread นี้ ผู้เรียกไปดูเอง)
    Stopped,
}

// futex (fast userspace mutex): "ถ้าค่าที่ address ยังเป็น expected ให้หลับจนกว่าจะมีคนปลุก"
// ต้องเช็กค่ากับหลับในจังหวะเดียว (ปิด interrupt) ไม่งั้นคนปลุกอาจมาระหว่างกลาง แล้วเราหลับไปตลอด
// ผู้เรียกตรวจแล้วว่า address อยู่ในโปรแกรม หาร 4 ลงตัว และมีหน้าจริง (process.rs)
// key = ปลุกด้วยกุญแจไหน (vm::futex_key: หน่วยความจำที่ใช้ร่วมกันหลายโปรแกรมได้กุญแจเดียวกัน)
pub fn futex_wait(address: u64, key: (u32, u64), expected: u32, until: u64) -> FutexWait {
    loop {
        // หน้านี้อาจถูกย้ายลง swap: เอากลับมาก่อน แล้วค่อยปิด interrupt ดูค่า (ตอนนั้น page fault ไม่ได้)
        if crate::vm::fault_in(address, 4, false).is_err() {
            return FutexWait::Stopped;
        }
        if let Some(result) = futex_try(address, key, expected, until) {
            return result;
        }
    }
}

// None = หน้าหายไปพอดี ลองใหม่
fn futex_try(address: u64, key: (u32, u64), expected: u32, until: u64) -> Option<FutexWait> {
    let mut early = None;
    let mut gone = false;
    block(|s| {
        let me = s.current();
        if s.slots[me].stop {
            early = Some(FutexWait::Stopped);
            return false;
        }
        if core::mem::take(&mut s.slots[me].signal) {
            early = Some(FutexWait::Signal);
            return false;
        }
        match crate::vm::peek(address) {
            None => {
                gone = true;
                return false;
            }
            Some(value) if value != expected => {
                early = Some(FutexWait::Changed);
                return false;
            }
            _ => {}
        }
        s.slots[me].futex_woken = false;
        s.slots[me].state = State::Futex { key, until };
        true // หลับ กลับมาหลัง block ตอนตื่น
    });
    if gone {
        return None;
    }
    if early.is_some() {
        return early;
    }
    Some(with(|s| {
        let me = s.current();
        let slot = &mut s.slots[me];
        if slot.stop {
            FutexWait::Stopped
        } else if slot.futex_woken {
            FutexWait::Woken
        } else if core::mem::take(&mut slot.signal) {
            FutexWait::Signal
        } else {
            FutexWait::TimedOut
        }
    }))
}

// มี signal ใหม่ถึงโปรแกรมนี้: thread ที่หลับใน futex ต้องตื่นมาดู (ที่กำลังจะหลับก็เห็นธงนี้ก่อน)
pub fn signal_arrived(process: u32) {
    with(|s| {
        let mut woken = 0;
        for slot in s.slots[..s.top].iter_mut().filter(|t| t.process == process) {
            slot.signal = true;
            if matches!(slot.state, State::Futex { .. }) {
                slot.futex_woken = false;
                slot.state = State::Ready;
                woken += 1;
            }
        }
        s.kick(woken);
    });
}

// ปลุก thread ของโปรแกรมนี้ที่หลับรอ address อยู่ ไม่เกิน limit ตัว คืนจำนวนที่ปลุก
pub fn futex_wake(key: (u32, u64), limit: usize) -> usize {
    with(|s| s.wake(key, limit))
}

impl Scheduler {
    fn wake(&mut self, at: (u32, u64), limit: usize) -> usize {
        let mut woken = 0;
        let from = self.current();
        // เริ่มหาจากช่องถัดจากเรา วนรอบ: ไม่ให้ช่องต้น ๆ ถูกปลุกก่อนเสมอจนช่องท้ายอดได้ทำ
        let top = self.top;
        for step in 1..=top {
            if woken >= limit {
                break;
            }
            let slot = &mut self.slots[(from + step) % top];
            if matches!(slot.state, State::Futex { key, .. } if key == at) {
                slot.state = State::Ready;
                slot.futex_woken = true;
                woken += 1;
            }
        }
        self.kick(woken);
        woken
    }

    // สั่งทุก thread ของโปรแกรมให้หยุด (ปลุกตัวที่หลับอยู่ด้วย) แต่ละตัวจบเองที่ system call หรือที่ timer ถัดไป
    fn stop_group(&mut self, process: u32) {
        if process == 0 {
            return;
        }
        for slot in self.slots.iter_mut().filter(|t| t.process == process) {
            slot.request_stop();
        }
        self.kick(MAX_CPUS);
    }

    // จดเหตุที่โปรแกรมจบ (คนแรกที่จดได้ไป) แล้วหยุดทุก thread
    fn end_group(&mut self, process: u32, end: GroupEnd) {
        if process == 0 {
            return;
        }
        if let Some(first) = self.slots.iter_mut().find(|t| t.id == process && t.state != State::Free) {
            if first.group_end.is_none() && !matches!(first.state, State::Done(_)) {
                first.group_end = Some(end);
            }
        }
        self.stop_group(process);
    }
}

impl Slot {
    fn request_stop(&mut self) {
        if matches!(self.state, State::Free | State::Done(_)) {
            return;
        }
        self.stop = true;
        if matches!(self.state, State::Sleeping(_) | State::Futex { .. }) {
            self.state = State::Ready; // ปลุกให้มาเห็นคำสั่งหยุด
        }
    }
}

// เรียกใน interrupt (int 0x80): จดรีจิสเตอร์ของโปรแกรมไว้ คืนยอด stack เคอร์เนลของงานนี้
pub fn begin_syscall(frame: &InterruptFrame, fx: *mut u8) -> Option<u64> {
    with(|s| {
        let me = s.current();
        let slot = &mut s.slots[me];
        if !slot.user || slot.stack.is_null() {
            return None;
        }
        slot.user_context.frame = *frame;
        unsafe { core::ptr::copy_nonoverlapping(fx, slot.user_context.fx.as_mut_ptr(), crate::avx::AREA) };
        Some(window(slot.stack as u64) + STACK_SIZE as u64 - 16) // 16 ไบต์บนสุดเป็นของ stack_word
    })
}

pub fn user_context() -> Context {
    with(|s| s.slots[s.current()].user_context)
}

fn finish(exit: Exit, result: Option<String>) -> ! {
    // เราจะไม่แตะ stack ของโปรแกรมอีกแล้ว คนที่ join คืนหน่วยความจำของมันได้เลย
    // (เขียนนอก block: หน้านั้นอาจไม่อยู่ใน RAM และตอนปิด interrupt รอดิสก์ไม่ได้)
    let clear = set_clear_tid(0);
    if clear != 0 {
        crate::vm::poke(clear, 0);
        futex_wake((current_process(), clear), usize::MAX);
    }
    block(|s| {
        let (id, process) = {
            let me = &s.slots[s.current()];
            (me.id, me.process)
        };
        if process != 0 && id == process {
            s.stop_group(process); // thread แรกจบ = ทั้งโปรแกรมจบ
        }
        let slot = { let me = s.current(); &mut s.slots[me] };
        let exit = if exit == Exit::Finished && slot.stop { Exit::Stopped } else { exit };
        if exit == Exit::Crashed {
            // สาเหตุแสดงที่เดียวกับโปรแกรมที่พังด้วย exception
            slot.note = StrBuf::new();
            for c in result.as_deref().unwrap_or("").chars() {
                if !slot.note.push(c) {
                    break;
                }
            }
        }
        slot.result = result; // ย้าย String เข้าช่อง (ไม่ได้ขอ heap ใหม่)
        slot.state = State::Done(exit);
        ENDED.fetch_add(1, Ordering::AcqRel);
        true
    });
    unreachable!("a finished task was scheduled again");
}

// software interrupt 0x30 → scheduler เลือกงานถัดไป (ใช้ได้แม้ interrupt ปิดอยู่)
fn yield_inside() {
    unsafe { asm!("int 0x30") };
}

// ยก CPU ให้งานอื่นหนึ่งรอบ แล้วค่อยกลับมาทำต่อ (sched_yield ของ C)
pub fn yield_now() {
    yield_inside();
}

// หลับไป ticks ครั้งของ timer (100 = 1 วินาที)
pub fn sleep(ticks: u64) {
    let wake = crate::pic::ticks() + ticks;
    block(|s| {
        let me = s.current();
        if s.slots[me].stop {
            return false; // ถูกสั่งหยุดแล้ว ไม่ต้องหลับ
        }
        s.slots[me].state = State::Sleeping(wake);
        true
    });
}

// desktop: ถ้าไม่มีงานรอ ให้หลับจนกว่าจะเกิด interrupt (ระหว่างนั้นงานอื่นได้ CPU)
// เช็กตอนปิด interrupt: กันกรณี interrupt มาหลังเช็กแต่ก่อนหลับ (จะหลับทั้งที่มีงานค้าง)
pub fn wait_for_work(has_work: impl Fn() -> bool) {
    block(|s| {
        if has_work() {
            return false;
        }
        let me = s.current();
        s.slots[me].state = State::Waiting;
        true
    });
}

// ---------- งานช่วยที่ต้องตื่นเร็ว (framebuffer.rs แบ่งวาดหลายคอร์) ----------

// หลับจนกว่าจะมีคน unpark ถ้า has_work จริงอยู่แล้วไม่หลับ
// (เช็กขณะถือกุญแจตารางงาน คนปลุกจึงแทรกระหว่างเช็กกับหลับไม่ได้ has_work ห้ามรอกุญแจใด ๆ)
pub fn park(has_work: impl Fn() -> bool) {
    block(|s| {
        if has_work() {
            return false;
        }
        let me = s.current();
        s.slots[me].state = State::Parked;
        true
    });
}

pub fn unpark(ids: &[u32]) {
    with(|s| {
        let mut woken = 0;
        for slot in s.slots[..s.top].iter_mut() {
            if slot.state == State::Parked && ids.contains(&slot.id) {
                slot.state = State::Ready;
                woken += 1;
            }
        }
        s.kick(woken);
    });
}

// มีคอร์ว่างกี่คอร์ตอนนี้ (ไม่นับคอร์ที่ถาม)
pub fn idle_cores() -> usize {
    with(|s| {
        let me = cpu_id();
        (0..MAX_CPUS).filter(|&c| c != me && s.cores[c].online && s.cores[c].current == IDLE + c).count()
    })
}

// ---------- ความสำคัญ (nice) ----------

// ค่าของงาน/โปรแกรม id (0 = งานที่ถามเอง) พร้อมเจ้าของ
pub fn nice_of(id: u32) -> Option<(i8, u32)> {
    with(|s| {
        let me = s.current();
        let slot = if id == 0 { Some(&s.slots[me]) } else { s.slots[..s.top].iter().find(|t| t.id == id && t.state != State::Free) };
        slot.map(|t| (t.nice, t.cred.uid))
    })
}

// ตั้งให้ทุก thread ของโปรแกรม (คนเรียกตรวจสิทธิ์แล้ว)
pub fn set_nice(id: u32, nice: i8) {
    with(|s| {
        let me = s.current();
        let (id, process) = if id == 0 { (s.slots[me].id, s.slots[me].process) } else { (id, s.slots.iter().find(|t| t.id == id && t.state != State::Free).map_or(0, |t| t.process)) };
        for t in s.slots[..s.top].iter_mut().filter(|t| t.state != State::Free && (t.id == id || (process != 0 && t.process == process))) {
            t.nice = nice.clamp(-20, 19);
        }
    });
}

// desktop บอกว่าผู้ใช้กำลังใช้โปรแกรมไหนอยู่ (0 = ไม่มี)
pub fn set_foreground(process: u32) {
    with(|s| s.foreground = process);
}

fn tsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

// งานนี้มีเส้นตาย (เหมือน SCHED_FIFO ของ Linux) ใช้กับงานที่ทำนิดเดียวแล้วหลับเท่านั้น ไม่งั้นงานอื่นอด CPU
pub fn set_realtime(on: bool) {
    with(|s| {
        let me = s.current();
        s.slots[me].realtime = on;
    });
}

pub fn set_urgent(on: bool) {
    with(|s| {
        let me = s.current();
        s.slots[me].urgent = on;
    });
}

// งานเช็กเป็นระยะว่ามีคนสั่งหยุดไหม
pub fn should_stop() -> bool {
    with(|s| s.running && s.slots[s.current()].stop) // ก่อนระบบงานเริ่ม (ตอนบูต) ไม่มีใครสั่งหยุดได้
}

pub fn set_progress(percent: u8) {
    with(|s| {
        let me = s.current();
        s.slots[me].progress = percent.min(100);
    });
}

// สั่งหยุดงาน (งานจะเห็นแล้วจบเอง)
pub fn stop(id: u32) -> Result<(), &'static str> {
    with(|s| {
        let slot = s.slots.iter_mut().find(|slot| slot.state != State::Free && slot.id == id).ok_or("no such task")?;
        if !slot.killable {
            return Err("system task, cannot be stopped");
        }
        if let State::Done(_) = slot.state {
            return Err("task has already ended");
        }
        slot.request_stop();
        let process = slot.process;
        s.stop_group(process); // เป็นโปรแกรม: หยุดทุก thread
        Ok(())
    })
}

// ผลของงาน (ใช้แบบ waitpid ของ Unix: รับผลแล้วช่องถูกล้าง)
pub enum Outcome {
    Running,
    Ended { exit: Exit, result: Option<String>, note: StrBuf<72> },
    NotFound,
}

pub fn collect(id: u32) -> Outcome {
    let mut end = None;
    let outcome = with(|s| {
        let Some(slot) = s.slots.iter_mut().find(|slot| slot.state != State::Free && slot.id == id) else {
            return Outcome::NotFound;
        };
        let State::Done(exit) = slot.state else {
            return Outcome::Running;
        };
        // take = เอาค่าออกมา ทิ้ง None ไว้ (ย้าย ไม่ได้ขอ heap)
        let outcome = Outcome::Ended { exit, result: slot.result.take(), note: slot.note };
        slot.detached = true; // reap() คืน stack แล้วล้างช่องให้
        end = slot.group_end.take();
        outcome
    });
    // thread อื่นเป็นคนทำให้โปรแกรมจบ: ใช้เหตุนั้นแทน (จัดข้อความนอก with เพราะต้องใช้ heap)
    match (outcome, end) {
        (Outcome::Ended { note, .. }, Some(GroupEnd::Code(code))) => {
            Outcome::Ended { exit: Exit::Finished, result: Some(alloc::format!("exit code {}", code)), note }
        }
        (Outcome::Ended { result, note, .. }, Some(GroupEnd::Crashed)) => Outcome::Ended { exit: Exit::Crashed, result, note },
        (outcome, _) => outcome,
    }
}

// ไม่มีใครรอผลของงานนี้ (ผลส่งทางอื่น) แต่ให้ทำต่อจนเสร็จ: จบเมื่อไร reap() ล้างช่องทิ้งเลย
pub fn release(id: u32) {
    with(|s| {
        if let Some(slot) = s.slots.iter_mut().find(|slot| slot.state != State::Free && slot.id == id) {
            slot.detached = true;
        }
    });
}

// ไม่มีใครรอผลงานนี้แล้ว (เช่นปิด terminal ที่สั่งงาน): ขอให้หยุด แล้วจบเมื่อไรล้างทิ้งเลย
// เหมือน Linux ที่ส่ง SIGHUP ให้งานเบื้องหลังตอนปิด terminal
pub fn detach(id: u32) {
    with(|s| {
        if let Some(slot) = s.slots.iter_mut().find(|slot| slot.state != State::Free && slot.id == id) {
            slot.detached = true;
            slot.request_stop();
            let process = slot.process;
            s.stop_group(process);
        }
    });
}

// คืน stack ของงานที่จบแล้ว (desktop เรียกเป็นระยะ: งานคืน stack ของตัวเองไม่ได้เพราะยังยืนอยู่บนมัน
// และ interrupt handler ห้ามแตะ heap)
pub fn reap() {
    // ที่จบแล้วมีกี่ตัว: จองที่ไว้ก่อน เพราะข้างใน with ห้ามขอ heap (มาเพิ่มระหว่างนี้ = เก็บรอบหน้า)
    let count = with(|s| s.slots[..s.top].iter().filter(|t| matches!(t.state, State::Done(_)) && (!t.stack.is_null() || t.detached)).count());
    if count == 0 {
        return;
    }
    let mut stacks: Vec<(*mut u8, usize)> = Vec::with_capacity(count);
    let mut results: Vec<Option<String>> = Vec::with_capacity(count);
    let mut spaces: Vec<Option<Arc<crate::vm::Space>>> = Vec::with_capacity(count);
    let mut times: Vec<(u32, u64)> = Vec::with_capacity(count); // เวลา CPU ของ thread ที่จบ: ยกให้ thread แรกของโปรแกรม
    with(|s| {
        for slot in s.slots[..s.top].iter_mut() {
            if stacks.len() == count {
                break;
            }
            // on_core = คอร์ที่ทำงานนี้ยังยืนอยู่บน stack ของมัน (เพิ่งจบ ยังสลับออกไม่เสร็จ) รอรอบหน้า
            if matches!(slot.state, State::Done(_)) && !slot.on_core {
                if slot.stack.is_null() && !slot.detached {
                    continue; // รอคนมารับผล ไม่มีอะไรให้คืน
                }
                stacks.push((core::mem::replace(&mut slot.stack, core::ptr::null_mut()), slot.stack_size));
                spaces.push(slot.space.take()); // หน่วยความจำของโปรแกรม: คืนนอก with (ห้ามแตะ heap ตอนปิด interrupt)
                (slot.cr3, slot.low) = (0, 0);
                if slot.process != slot.id && slot.process != 0 {
                    times.push((slot.process, core::mem::take(&mut slot.spent)));
                }
                if slot.detached {
                    results.push(slot.result.take());
                    slot.state = State::Free;
                }
            }
        }
        for &(process, spent) in &times {
            if let Some(first) = s.slots[..s.top].iter_mut().find(|t| t.id == process) {
                first.spent += spent;
            }
        }
        while s.top > 1 && s.slots[s.top - 1].state == State::Free {
            s.top -= 1;
        }
    });
    // ออกจาก with แล้ว (interrupt เปิด) ค่อยคืน heap
    for (stack, size) in stacks {
        if !stack.is_null() {
            free_stack(stack, size);
        }
    }
    drop(results);
    drop(spaces);
}

#[derive(Clone, Copy)]
pub struct TaskInfo {
    pub id: u32,
    pub name: StrBuf<24>,
    pub state: State,
    pub cpu_percent: u32,
    pub cpu_seconds: u64,
    pub progress: u8,
    pub killable: bool,
    pub age_seconds: u64,
    pub uid: u32,
    pub nice: i8,
    pub user: bool,    // โปรแกรม ring 3
    pub memory: usize, // ไบต์: หน่วยความจำของโปรแกรม + stack เคอร์เนลของทุก thread
    pub threads: u32, // จำนวน thread (งานของเคอร์เนล = 1)
}

// รายชื่องานทั้งหมด (สำหรับ ps และ System Monitor) โปรแกรมหนึ่งตัว = หนึ่งแถว รวม CPU ของทุก thread
pub fn list() -> Vec<TaskInfo> {
    let now = crate::pic::ticks();
    // จองที่ไว้ก่อนเข้า with: push ข้างในจึงไม่ขอ heap (ความจุพอเสมอ)
    let mut list: Vec<TaskInfo> = Vec::with_capacity(MAX_TASKS);
    with(|s| {
        for (i, slot) in s.slots.iter().enumerate().take(MAX_TASKS + 1) {
            if list.len() == list.capacity() || slot.state == State::Free || (slot.process != 0 && slot.process != slot.id) {
                continue; // ช่องว่าง หรือ thread รอง (นับรวมที่แถวของโปรแกรม)
            }
            let mut info = TaskInfo {
                id: slot.id,
                name: slot.name,
                state: slot.state,
                cpu_percent: slot.cpu_percent,
                cpu_seconds: slot.cpu_ticks,
                progress: slot.progress,
                killable: slot.killable,
                age_seconds: (now - slot.started) / crate::pic::TIMER_HZ,
                uid: slot.cred.uid,
                nice: slot.nice,
                user: slot.process != 0,
                memory: slot.space.as_ref().map_or(0, |s| s.pages.load(Ordering::Relaxed) * 4096) + if slot.stack.is_null() { 0 } else { slot.stack_size },
                threads: 1,
            };
            if slot.process != 0 {
                for t in s.slots.iter().filter(|t| t.process == slot.process && t.id != slot.id && t.state != State::Free) {
                    info.cpu_percent += t.cpu_percent;
                    info.cpu_seconds += t.cpu_ticks;
                    if !matches!(t.state, State::Done(_)) {
                        info.threads += 1;
                        info.memory += t.stack_size;
                    }
                    // มี thread ไหนทำงานอยู่ = โปรแกรมทำงานอยู่ (thread แรกมักหลับรอตัวอื่น)
                    if t.state == State::Ready && !matches!(info.state, State::Done(_)) {
                        info.state = State::Ready;
                    }
                }
            }
            if i == IDLE {
                // รวม idle ทุกคอร์: % = ค่าเฉลี่ย (100 = ทั้งเครื่องว่าง) เวลา = รวมกัน
                let n = cores() as u32;
                for t in s.slots[IDLE + 1..].iter().filter(|t| t.state != State::Free) {
                    info.cpu_percent += t.cpu_percent;
                    info.cpu_seconds += t.cpu_ticks;
                }
                info.cpu_percent /= n;
                info.threads = n;
            }
            info.cpu_seconds /= crate::pic::TIMER_HZ;
            list.push(info);
        }
    });
    list.sort_by_key(|t| t.id);
    list
}

pub fn switches() -> u64 {
    with(|s| s.switches)
}

// ---------- ส่วนที่ทำงานใน interrupt ----------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Event {
    Timer, // timer tick: นับเวลา CPU, ปลุกงาน, สลับแบบ round robin
    Input, // แป้นพิมพ์/เมาส์: ปลุก desktop
    Yield, // งานยอมคืน CPU เอง
    Kick,  // คอร์อื่นบอกว่ามีงานใหม่
}

// เรียกจาก interrupt_dispatch: frame/fx คือสถานะของงานที่ถูกขัด (อยู่บน stack ของ interrupt ของคอร์นี้)
pub fn on_interrupt(frame: &mut InterruptFrame, fx: *mut u8, event: Event) {
    let s = unsafe { &mut *(&raw mut SCHEDULER) };
    let cpu = cpu_id();
    lock_table();
    if s.running && s.cores[cpu].online {
        schedule(s, cpu, frame, fx, event);
    }
    unlock_table();
}

fn schedule(s: &mut Scheduler, cpu: usize, frame: &mut InterruptFrame, fx: *mut u8, event: Event) {
    let now = crate::pic::ticks();
    let me = s.cores[cpu].current;
    s.cores[cpu].kicked = false;

    // จดเวลาที่งานนี้เพิ่งใช้ไป (ไม่เกิน 1 วินาที: เครื่องเสมือนอาจถูกหยุดไว้ทั้งเครื่อง)
    let clock = tsc();
    let spent = clock.wrapping_sub(s.cores[cpu].since).min(100 * s.per_tick);
    s.cores[cpu].since = clock;
    if me < MAX_TASKS {
        s.slots[me].used = s.used(me) + spent * 1024 / s.weight(me);
        s.slots[me].spent += spent;
    }
    if cpu == 0 && event == Event::Timer {
        let tick = clock.wrapping_sub(s.tick_tsc);
        // ค่าเฉลี่ยเคลื่อนที่: tick เดียวที่มาช้าไม่ทำให้เพี้ยน
        s.per_tick = if s.tick_tsc == 0 { 0 } else if s.per_tick == 0 { tick } else { (s.per_tick * 15 + tick.min(4 * s.per_tick)) / 16 };
        s.tick_tsc = clock;
    }

    // โปรแกรมผู้ใช้ที่ถูกสั่งหยุดและกำลังรันใน ring 3: หยุดได้ทันที (ไม่ได้ถือกุญแจของเคอร์เนลอยู่)
    if s.slots[me].user && s.slots[me].stop && frame.cs & 3 == 3 {
        s.slots[me].state = State::Done(Exit::Stopped);
        ENDED.fetch_add(1, Ordering::AcqRel);
    }

    if event == Event::Timer {
        // คิดเวลา CPU ให้งานที่โดนขัด (วิธีสุ่มดูแบบนี้ Linux รุ่นแรก ๆ ก็ใช้) แต่ละคอร์คิดของตัวเอง
        s.slots[me].cpu_ticks += 1;
        s.slots[me].window_ticks += 1;
    }

    // คอร์แรกเป็นเจ้าของนาฬิกา: คิด % ทุกวินาที และปลุกงานที่ถึงเวลา
    let mut desktop_woke = false;
    let mut woken = 0;
    if cpu == 0 && event != Event::Kick {
        if event == Event::Timer && now - s.window_start >= crate::pic::TIMER_HZ {
            for slot in s.slots.iter_mut() {
                slot.cpu_percent = slot.window_ticks * 100 / (now - s.window_start) as u32;
                slot.window_ticks = 0;
            }
            s.window_start = now;
        }
        for (i, slot) in s.slots[..s.top].iter_mut().enumerate() {
            match slot.state {
                State::Sleeping(until) | State::Futex { until, .. } if until <= now => {
                    slot.state = State::Ready;
                    woken += 1;
                }
                State::Waiting if event != Event::Yield => {
                    slot.state = State::Ready;
                    desktop_woke |= i == DESKTOP;
                }
                _ => {}
            }
        }
    }

    let next = if desktop_woke {
        DESKTOP // มีแป้นพิมพ์/เมาส์/เวลาเดิน: ให้หน้าจอได้ทำก่อน
    } else if s.slots[me].state == State::Ready && (event == Event::Input || (s.slots[me].urgent && event != Event::Yield)) {
        me // interrupt ของอุปกรณ์ที่ไม่มีใครรอ ทำงานเดิมต่อ
    } else {
        pick(s, cpu, event)
    };
    switch_to(s, cpu, next, frame, fx);
    // งานเบื้องหลังที่เพิ่งถูกแย่ง CPU ไปทำต่อบนคอร์อื่นที่ว่างได้เลย
    if next != me && me != DESKTOP && me < MAX_TASKS && s.slots[me].state == State::Ready {
        s.kick_idle(1);
    }
    if woken > 0 {
        s.kick(woken);
    }
}

// เลือกงานถัดไปของคอร์นี้: งานที่พร้อมและใช้ CPU ไปน้อยที่สุด (ถ่วงด้วย nice) ไม่มีใครพร้อมเลยก็ให้ idle ของคอร์
// desktop ทำบนคอร์แรกเท่านั้น และได้ก่อนเสมอเมื่อพร้อม
fn pick(s: &mut Scheduler, cpu: usize, event: Event) -> usize {
    let me = s.cores[cpu].current;
    let still = s.slots[me].state == State::Ready; // ยังมีงานทำอยู่ ไม่ได้หลับหรือจบ
    let desktop_ready = cpu == 0 && s.slots[DESKTOP].state == State::Ready;
    if desktop_ready && me != DESKTOP {
        return DESKTOP;
    }
    // ไม่เลือกตัวเองซ้ำ: ถ้ามันยก CPU เพราะรอกุญแจ เจ้าของกุญแจต้องได้ทำต่อ
    if let Some(i) = (1..s.top).find(|&i| i != me && s.slots[i].realtime && s.slots[i].state == State::Ready && !s.slots[i].on_core) {
        return i;
    }
    if event == Event::Yield && still {
        return take_turn(s, cpu);
    }
    let mut best = None;
    for i in 1..s.top {
        // on_core: คอร์อื่นทำอยู่ (ถ้าเป็นงานของเราเอง ทำต่อได้)
        if s.slots[i].state == State::Ready && (!s.slots[i].on_core || i == me) {
            let used = s.used(i);
            if best.is_none_or(|(least, _)| used < least) {
                best = Some((used, i));
            }
        }
    }
    let Some((used, i)) = best else { return if desktop_ready { DESKTOP } else { IDLE + cpu } };
    if desktop_ready && event == Event::Timer && s.used(DESKTOP) <= used {
        return DESKTOP; // วาดยาวหลาย tick: ได้ทำต่อจนกว่าจะเกินส่วนของตัวเอง
    }
    // ถูกเรียกให้เลือกใหม่กลางคัน: ต่างกันนิดเดียวไม่คุ้มสลับ
    if event == Event::Kick && still && me != i && (1..MAX_TASKS).contains(&me) && used + s.per_tick / 2 > s.used(me) {
        return me;
    }
    s.floor = s.floor.max(used);
    i
}

// งานที่ยก CPU ทั้งที่ยังมีงานทำ (มักรอกุญแจที่คนอื่นถืออยู่): ห้ามดูว่าใครใช้น้อยสุด
// เพราะคนรอสองคนจะสลับกันเองไปเรื่อย ๆ โดยเจ้าของกุญแจไม่ได้ทำเลย = ค้าง
// รู้ว่าใครถือก็ให้คนนั้น ไม่รู้ก็วนทีละช่องจนครบทุกงาน (round robin)
fn take_turn(s: &mut Scheduler, cpu: usize) -> usize {
    let me = s.cores[cpu].current;
    let ready = |t: &Slot| t.state == State::Ready && !t.on_core;
    let owner = core::mem::replace(&mut s.slots[me].waits_for, 0);
    if owner != 0 {
        if let Some(i) = (1..s.top).find(|&i| i != me && window(s.slots[i].stack as u64) == owner && ready(&s.slots[i])) {
            return i;
        }
    }
    for step in 1..=s.top {
        let i = (s.turn + step) % s.top;
        if i != DESKTOP && i != me && ready(&s.slots[i]) {
            s.turn = i;
            return i;
        }
    }
    me // ไม่มีคนอื่นพร้อม
}

fn switch_to(s: &mut Scheduler, cpu: usize, next: usize, frame: &mut InterruptFrame, fx: *mut u8) {
    let me = s.cores[cpu].current;
    if next == me {
        return;
    }
    // เก็บสถานะงานเดิม แล้ววางสถานะงานใหม่ทับลงไปบน stack ของ interrupt
    s.slots[me].waits_for = 0;
    let old = &mut s.slots[me].context;
    old.frame = *frame;
    unsafe {
        core::ptr::copy_nonoverlapping(fx, old.fx.as_mut_ptr(), crate::avx::AREA);
        let new = &s.slots[next].context;
        *frame = new.frame;
        core::ptr::copy_nonoverlapping(new.fx.as_ptr(), fx, crate::avx::AREA);
    }
    s.cores[cpu].current = next;
    if !s.slots[next].stack.is_null() {
        crate::paging::forget(s.slots[next].stack as u64); // หน้ากันชนของมันอาจเพิ่งถูกตั้งจากคอร์อื่น
    }
    s.switches += 1;
    // TLS ของ thread ใหม่ (เคอร์เนลเองไม่ใช้ fs จึงสลับเฉพาะตอนเป็นงานของโปรแกรม)
    if s.slots[next].user {
        load_fs_base(s.slots[next].fs_base);
    }
    // งานใหม่ใช้ตารางหน้าคนละชุด: เปลี่ยน CR3 (โค้ดเคอร์เนลตรงนี้ map เหมือนกันทุกชุด จึงทำต่อได้)
    let cr3 = if s.slots[next].cr3 != 0 { s.slots[next].cr3 } else { kernel_cr3() };
    if cr3 != 0 && cr3 != read_cr3() {
        unsafe { asm!("mov cr3, {}", in(reg) cr3, options(nostack, preserves_flags)) };
    }
    crate::interrupts::set_tables(s.slots[next].low, cr3);
    // เก็บสถานะครบและเลิกใช้ตารางหน้าของงานเดิมแล้ว ตั้งแต่ปล่อยกุญแจ คอร์อื่นหยิบงานเดิมไปทำต่อได้
    s.slots[next].on_core = true;
    s.slots[me].on_core = false;
}

// จดว่างานที่คอร์นี้ทำอยู่พัง (ต้องถือกุญแจแล้ว) คืน false ถ้าเป็นงานที่ปิดเดี่ยว ๆ ไม่ได้ (desktop, idle, งานระบบ)
fn mark_crashed(s: &mut Scheduler, reason: core::fmt::Arguments) -> bool {
    let me = s.current();
    if !s.running || !s.slots[me].killable {
        return false;
    }
    let slot = &mut s.slots[me];
    slot.note = StrBuf::new();
    let _ = slot.note.write_fmt(reason);
    let (note, process) = (slot.note, slot.process);
    slot.state = State::Done(Exit::Crashed);
    ENDED.fetch_add(1, Ordering::AcqRel);
    if process != 0 {
        // thread เดียวพัง หน่วยความจำที่ใช้ร่วมกันเชื่อไม่ได้แล้ว: ปิดทั้งโปรแกรม (Linux ก็ทำแบบนี้)
        if let Some(first) = s.slots.iter_mut().find(|t| t.id == process && t.state != State::Free) {
            if first.group_end.is_none() {
                first.note = note;
            }
        }
        s.end_group(process, GroupEnd::Crashed);
    }
    true
}

// exception ในงานเบื้องหลัง: ปิดแค่งานนั้นแล้วไปทำงานอื่น (คืน true) ระบบไม่ล่มทั้งเครื่อง
// ถ้าเป็น desktop หรือ idle คืน false ให้ panic ตามเดิม
pub fn crash_current(frame: &mut InterruptFrame, fx: *mut u8, reason: core::fmt::Arguments) -> bool {
    let s = unsafe { &mut *(&raw mut SCHEDULER) };
    lock_table_after_crash();
    let handled = mark_crashed(s, reason);
    if handled {
        let cpu = cpu_id();
        let next = pick(s, cpu, Event::Yield);
        switch_to(s, cpu, next, frame, fx);
    }
    unlock_table();
    handled
}

// SpinLock เรียกระหว่างรอกุญแจ: ถ้าอยู่ในงานปกติ (interrupt เปิด) ให้งานอื่นทำก่อน
// เจ้าของกุญแจจะได้ทำต่อจนปล่อย แทนที่เราจะวนเปล่า ๆ จนหมดเวลา
pub fn relax() {
    relax_for(0)
}

// ตอนนี้อยู่บน stack ไหน (SpinLock จดไว้ว่าใครถือ)
#[inline(always)]
pub fn here() -> u64 {
    let rsp: u64;
    unsafe { asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags)) };
    rsp
}

// หลับได้ไหมตอนนี้ (ระบบหลายงานเริ่มแล้ว และไม่ได้ปิด interrupt อยู่)
pub fn can_sleep() -> bool {
    let flags: u64;
    unsafe { asm!("pushfq", "pop {}", out(reg) flags) };
    unsafe { (*(&raw const SCHEDULER)).running && flags & (1 << 9) != 0 }
}

// ---------- รอดิสก์ ----------
// ดิสก์ทำงานเสร็จแล้วส่ง interrupt: งานที่รออยู่หลับได้จริง ไม่ต้องวนถามจนกินทั้งคอร์
static DISK_DONE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static DISK_WAITER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

// เรียกก่อนสั่งดิสก์ (ถือกุญแจของดิสก์อยู่ จึงมีคนรอได้ทีละคน)
pub fn expect_disk() {
    if !can_sleep() {
        return; // ตอนบูตยังไม่มีงานไหนให้ปลุก
    }
    DISK_WAITER.store(current_id(), Ordering::Release);
    DISK_DONE.store(false, Ordering::Release);
}

// หลับจนดิสก์เรียก หรือครบ 2 tick (interrupt หายได้ในเครื่องแปลก ๆ คนเรียกต้องถามสถานะเองอีกที)
pub fn wait_disk() {
    let wake = crate::pic::ticks() + 2;
    block(|s| {
        if DISK_DONE.swap(false, Ordering::AcqRel) {
            return false;
        }
        let me = s.current();
        s.slots[me].state = State::Sleeping(wake);
        true
    });
}

// จาก interrupt ของดิสก์
pub fn disk_done() {
    DISK_DONE.store(true, Ordering::Release);
    let id = DISK_WAITER.load(Ordering::Acquire);
    with(|s| {
        if let Some(slot) = s.slots[..s.top].iter_mut().find(|t| t.id == id && matches!(t.state, State::Sleeping(_))) {
            slot.state = State::Ready;
            s.kick(1);
        }
    });
}

// owner = rsp ของคนที่ถือกุญแจ: ถ้าเขารอ CPU อยู่ ยกให้เขาเลย ไม่ต้องรอให้วนถึง (เขาอาจเป็นงาน nice สูงที่แทบไม่ได้ CPU)
pub fn relax_for(owner: u64) {
    let flags: u64;
    unsafe { asm!("pushfq", "pop {}", out(reg) flags) };
    let running = unsafe { (*(&raw const SCHEDULER)).running };
    if running && flags & (1 << 9) != 0 {
        // งานด่วนที่รอกุญแจต้องยอมเป็นงานธรรมดาจนกว่าจะได้ ไม่งั้นมันถูกเลือกก่อนทุกครั้ง
        // แล้วคนที่ถือกุญแจ (งานธรรมดา) ไม่มีวันได้ทำจนปล่อย (priority inversion: เคยค้างทุกงานตอนเปิดเครื่อง)
        let urgent = with(|s| {
            let me = s.current();
            s.slots[me].waits_for = window(owner);
            core::mem::replace(&mut s.slots[me].realtime, false)
        });
        yield_inside();
        if urgent {
            set_realtime(true);
        }
    } else {
        core::hint::spin_loop();
    }
}

// panic ในงานเบื้องหลัง (เช่น ตัวเลขล้น): จบงานนั้นแบบ crash แทนการหยุดทั้งระบบ
// ใช้ได้ถ้าเรียกจากงานที่ killable เท่านั้น คืนมาแปลว่าไม่ใช่งานแบบนั้น
pub fn crash_from_panic(reason: core::fmt::Arguments) {
    let on = interrupts_off();
    lock_table_after_crash();
    let handled = mark_crashed(unsafe { &mut *(&raw mut SCHEDULER) }, reason);
    unlock_table();
    if handled {
        yield_inside(); // ไม่กลับมาอีก
    }
    interrupts_restore(on);
}
