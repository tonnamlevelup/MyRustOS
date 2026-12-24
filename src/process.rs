// process.rs — โปรแกรมผู้ใช้: โหลดไฟล์ ELF, ตารางหน้าแยกต่อโปรแกรม, ring 3, system call
//
// แนวคิด OS:
// - "process" = โปรแกรมที่กำลังรัน + หน่วยความจำของมันเอง โปรแกรมแต่ละตัวมีตารางหน้า (P4) ของตัวเอง
//   ที่อยู่ 0x400000000000 ของโปรแกรม A กับ B ชี้ไปที่ RAM คนละก้อน จึงยุ่งกันไม่ได้
// - ทุกตารางหน้าของ process ก๊อปช่องของเคอร์เนลมาด้วย (เคอร์เนลจึงทำงานต่อได้ตอนโปรแกรมเรียก system call)
//   แต่หน้าของเคอร์เนลไม่มีบิต U (user) ถ้าโปรแกรมแตะ = page fault → เคอร์เนลปิดโปรแกรมนั้น ระบบไม่เป็นไร
// - เข้าสู่ ring 3: วางเฟรมปลอมบน stack (rip = ทางเข้าโปรแกรม, cs = segment ของ user ที่ DPL 3, rsp = stack ของโปรแกรม)
//   แล้วสั่ง iretq CPU คิดว่า "กลับ" ไป ring 3 จึงลดสิทธิ์ให้เอง (ไม่มีคำสั่ง "ลดสิทธิ์" ตรง ๆ)
// - system call (int 0x80): CPU กระโดดเข้า stub ของเคอร์เนล (ring 0, interrupt ปิดอยู่)
//   ทำงานยาว ๆ ในนั้นไม่ได้ (ล็อก/heap/หลับ ใช้ไม่ได้ใน interrupt) จึงแค่จดรีจิสเตอร์ของโปรแกรมไว้
//   แล้ว "กลับ" ไปที่ syscall_entry บน stack เคอร์เนลของงานนั้นแทน (เปิด interrupt) ที่นั่นทำอะไรก็ได้แบบงานปกติ
//   เสร็จแล้วค่อยคืนรีจิสเตอร์ทั้งหมดแล้ว iretq กลับ ring 3
// - เหมือน Linux: เคอร์เนลไม่เชื่อ pointer ที่โปรแกรมส่งมา ต้องเช็กว่าอยู่ในช่วงของ user ก่อนแตะ

use crate::interrupts::InterruptFrame;
use crate::gfx::Rect;
use alloc::format;
use crate::spin::SpinLock;
use crate::tasks::{self, Context, Exit};
use alloc::sync::Arc;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

pub use crate::vm::{in_user, USER_BASE};
use crate::vm::{self, AddressSpace, Fault, Region, Space, UserBytes, EXEC, READ, WRITE};

const OWN_SIZE: u64 = 0x4000_0000; // โปรแกรมของเราเอง (ไม่ใช่ Linux) วางทุกอย่างใน 1 GiB แรก stack อยู่ท้ายช่วง
const OWN_END: u64 = USER_BASE + OWN_SIZE;
pub const STACK_PAGES: u64 = 64;
pub const KERNEL_RESERVE: usize = 24 << 20;
const STACK_GUARD: u64 = 9 << 20; // heap (brk) ห้ามโตเข้าใกล้ stack เกินนี้ (stack โตได้ 8 MiB)

// ---------- โหลด ELF ----------

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(b[at..at + 8].try_into().unwrap())
}

// คืน (ที่อยู่ทางเข้า, address space, ต้น heap = ท้ายส่วนสุดท้ายของโปรแกรม) หรือข้อความบอกว่าทำไมโหลดไม่ได้
fn load(elf: &[u8]) -> Result<(u64, Arc<Space>, u64), &'static str> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" || elf[4] != 2 || u16_at(elf, 0x12) != 0x3E {
        return Err("not a 64-bit x86 ELF program");
    }
    let entry = u64_at(elf, 0x18);
    let phoff = u64_at(elf, 0x20) as usize;
    let phentsize = u16_at(elf, 0x36) as usize;
    let phnum = u16_at(elf, 0x38) as usize;
    let space = Space::new(AddressSpace::new(USER_BASE), false);
    let mut end = USER_BASE;
    let in_user = |a: u64, n: u64| a >= USER_BASE && a.checked_add(n).map_or(false, |end| end <= OWN_END - STACK_GUARD);
    for i in 0..phnum {
        let ph = phoff + i * phentsize;
        if ph + 56 > elf.len() || u32_at(elf, ph) != 1 {
            continue; // PT_LOAD เท่านั้น
        }
        let (offset, vaddr, file_size, mem_size) = (u64_at(elf, ph + 8) as usize, u64_at(elf, ph + 16), u64_at(elf, ph + 32) as usize, u64_at(elf, ph + 40) as usize);
        if mem_size == 0 {
            continue;
        }
        if !in_user(vaddr, mem_size as u64) || file_size > mem_size || offset + file_size > elf.len() {
            return Err("program wants memory outside the user area");
        }
        let flags = u32_at(elf, ph + 4);
        let allowed = [(1, EXEC), (2, WRITE), (4, READ)].iter().filter(|(bit, _)| flags & bit != 0).fold(0, |a, (_, b)| a | b);
        space.with(|m| {
            // สองส่วนอาจอยู่ในหน้าเดียวกัน (ลิงก์แบบแน่น): หน้านั้นได้สิทธิ์ของทั้งคู่
            for page in (vaddr & !0xFFF..vaddr + mem_size as u64).step_by(4096) {
                match m.region_at(page).map(|(_, r)| r.allowed) {
                    Some(before) => { m.protect(page, page + 4096, before | allowed); }
                    None => m.insert(page, Region::memory(page + 4096, allowed)),
                }
            }
        });
        space.write(vaddr, &elf[offset..offset + file_size], 0).map_err(|_| "not enough memory")?;
        end = end.max(vaddr + mem_size as u64);
    }
    if !in_user(entry, 1) {
        return Err("bad entry point");
    }
    // stack ท้ายช่วง
    space.with(|m| m.insert(OWN_END - STACK_PAGES * 4096, Region { stack: true, ..Region::memory(OWN_END, READ | WRITE) }));
    Ok((entry, space, (end + 0xFFF) & !0xFFF))
}

// ---------- ช่องรับ/ส่งข้อความระหว่างโปรแกรมกับ terminal ----------

struct Pipe {
    pid: u32,
    output: String,
    input: VecDeque<u8>,
    ready: VecDeque<u8>, // บรรทัดที่กด Enter แล้วแต่โปรแกรมยังอ่านไม่หมด (อ่านทีละไม่กี่ไบต์ก็ได้)
    size: (u16, u16),    // แถว, ช่อง ของหน้าต่าง terminal
    typing: Vec<u8>,     // บรรทัดที่กำลังพิมพ์ ยังไม่กด Enter
    vt: bool,            // โปรแกรม Linux: เข้าใจรหัสควบคุมแบบ VT100 (ย้ายเคอร์เซอร์ สี)
    partial: Vec<u8>,    // ไบต์ท้ายของตัวอักษร UTF-8 ที่ยังมาไม่ครบ
}

pub fn set_vt(pid: u32) {
    if let Some(p) = PIPES.lock().iter_mut().find(|p| p.pid == pid) {
        p.vt = true;
    }
}

pub fn is_vt(pid: u32) -> bool {
    PIPES.lock().iter().any(|p| p.pid == pid && p.vt)
}

// terminal บอกขนาดตัวเอง (โปรแกรมถามได้ จะได้ตัดบรรทัดถูก)
pub fn set_size(pid: u32, rows: u16, columns: u16) {
    let changed = match PIPES.lock().iter_mut().find(|p| p.pid == pid) {
        Some(p) => core::mem::replace(&mut p.size, (rows, columns)) != (rows, columns),
        None => false,
    };
    if changed {
        crate::linux::window_resized(pid);
    }
}

pub fn size(pid: u32) -> (u16, u16) {
    PIPES.lock().iter().find(|p| p.pid == pid).map_or((22, 72), |p| p.size)
}

static PIPES: SpinLock<Vec<Pipe>> = SpinLock::new(Vec::new());

// terminal อ่านข้อความที่โปรแกรมพิมพ์ออกมา
pub fn take_output(pid: u32) -> String {
    PIPES.lock().iter_mut().find(|p| p.pid == pid).map(|p| core::mem::take(&mut p.output)).unwrap_or_default()
}

// terminal ส่งแป้นที่ผู้ใช้กดให้โปรแกรม
pub fn send_input(pid: u32, text: &str) {
    if let Some(p) = PIPES.lock().iter_mut().find(|p| p.pid == pid) {
        p.input.extend(text.bytes());
    }
    tasks::notify_event();
}

// ข้อความจากโปรแกรม Linux (linux.rs) ขึ้น terminal ของมัน ช้าไปเมื่อ terminal ยังไม่ทันอ่าน ไม่ทิ้งข้อความ
pub fn print(pid: u32, bytes: &[u8]) {
    loop {
        if let Some(p) = PIPES.lock().iter_mut().find(|p| p.pid == pid) {
            if p.output.len() < 64 * 1024 {
                p.partial.extend_from_slice(bytes);
                let data = core::mem::take(&mut p.partial);
                match core::str::from_utf8(&data) {
                    Ok(text) => p.output.push_str(text),
                    // ตัวสุดท้ายมาไม่ครบ: เก็บไว้ต่อกับการเขียนครั้งหน้า
                    Err(e) if e.error_len().is_none() => {
                        let (whole, rest) = data.split_at(e.valid_up_to());
                        p.output.push_str(&String::from_utf8_lossy(whole));
                        p.partial = rest.to_vec();
                    }
                    Err(_) => p.output.push_str(&String::from_utf8_lossy(&data)),
                }
                return;
            }
        } else {
            return;
        }
        if tasks::should_stop() {
            return;
        }
        tasks::sleep(1);
    }
}

// มีคนพิมพ์ครบบรรทัดรอให้อ่านไหม
pub fn has_line(pid: u32) -> bool {
    PIPES.lock().iter().any(|p| p.pid == pid && (!p.ready.is_empty() || p.input.iter().any(|&b| matches!(b, b'\n' | b'\r' | 4))))
}

pub fn has_key(pid: u32) -> bool {
    PIPES.lock().iter().any(|p| p.pid == pid && !(p.input.is_empty() && p.ready.is_empty()))
}

// แบบ "raw": ได้แป้นทันทีที่กด ไม่รอ Enter ไม่ขึ้นจอให้ (shell และ editor วาดเอง) None = ยังไม่มี
pub fn try_keys(pid: u32, buffer: &mut [u8]) -> Option<i64> {
    let mut pipes = PIPES.lock();
    let p = pipes.iter_mut().find(|p| p.pid == pid)?;
    let from = if p.ready.is_empty() { &mut p.input } else { &mut p.ready };
    let n = from.len().min(buffer.len());
    buffer.iter_mut().zip(from.drain(..n)).for_each(|(o, b)| *o = b);
    (n > 0).then_some(n as i64)
}

// closing = หน้าต่างที่สั่งมันถูกปิด (ไม่ใช่มันจบเอง)
pub fn forget(pid: u32, closing: bool) {
    crate::linux::forget(pid, closing);
    crate::audio::forget(pid);
    crate::media::forget(pid);
    crate::usergfx::forget(pid);
    // โปรแกรมจบ = เลิกทุกงานโหลดของมัน (หยุดงานเบื้องหลังด้วย ไม่ให้โหลดต่อเปล่า ๆ)
    let running: Vec<u32> = {
        let mut fetches = FETCHES.lock();
        let tasks = fetches.iter().filter(|f| f.pid == pid && f.result.is_none()).filter_map(|f| f.task).collect();
        fetches.retain(|f| f.pid != pid);
        tasks
    };
    for task in running {
        let _ = tasks::stop(task);
    }
    PIPES.lock().retain(|p| p.pid != pid);
    PROCS.lock().retain(|p| p.pid != pid);
}

// ---------- ข้อมูลของแต่ละโปรแกรม (แบบ "process control block" ของ Unix แต่เล็กมาก) ----------

// ไฟล์ที่โปรแกรมเปิดอยู่ (เนื้ออยู่ใน fs.rs ทุกโปรแกรมใช้ร่วมกัน ไฟล์บน FAT เขียนกลับตอน close)
struct OpenFile {
    handle: Arc<crate::fs::Handle>,
    pos: usize,
    readable: bool,
    writable: bool,
    append: bool,
}

struct Proc {
    pid: u32,
    cwd: String,
    args: String, // บรรทัดคำสั่งทั้งบรรทัด เช่น "lua hello.lua" (libc แยกเป็น argv เอง)
    heap_start: u64,
    brk: u64,                     // ท้าย heap ปัจจุบัน (malloc ของ libc ขยายด้วย system call brk)
    files: Vec<Option<OpenFile>>, // เลข fd = ตำแหน่งในนี้ (0 1 2 = แป้นพิมพ์/จอ จองไว้)
}

static PROCS: SpinLock<Vec<Proc>> = SpinLock::new(Vec::new());

// เลข error แบบ Linux (คืนเป็นค่าลบ เช่น -2 = ไม่มีไฟล์) libc แปลงเป็น errno
const EIO: i64 = 5;
const ENOENT: i64 = 2;
const EBADF: i64 = 9;
const ENOMEM: i64 = 12;
const EACCES: i64 = 13;
const ENODEV: i64 = 19;
const EEXIST: i64 = 17;
const EISDIR: i64 = 21;
const EINVAL: i64 = 22;
const EMFILE: i64 = 24;
const EFBIG: i64 = 27;
const EXDEV: i64 = 18; // โปรแกรมเจอเลขนี้จะก๊อปแล้วลบแทน
const ELOOP: i64 = 40;
const ETXTBSY: i64 = 26;
const EDQUOT: i64 = 122;
const ENOSPC: i64 = 28;
const EROFS: i64 = 30;
const ENOTEMPTY: i64 = 39;
const ERANGE: i64 = 34;
const EAGAIN: i64 = 11;
const EINTR: i64 = 4;
const ETIMEDOUT: i64 = 110;

pub fn errno(e: crate::fs::FsError) -> i64 {
    use crate::fs::FsError::*;
    -match e {
        NotFound | NoFolder => ENOENT,
        InvalidName => EINVAL,
        Exists => EEXIST,
        IsFolder => EISDIR,
        NotEmpty => ENOTEMPTY,
        ReadOnly => EROFS,
        DiskFull => ENOSPC,
        Quota => EDQUOT,
        TooBig => EFBIG,
        Denied => EACCES,
        CrossDisk => EXDEV,
        Busy => ETXTBSY,
        Loop => ELOOP,
        Special => EINVAL,
        DiskIo | Damaged | Stopped => EIO,
    }
}

// flags ของ open (ค่าเดียวกับ Linux)
const O_ACCMODE: u64 = 3;
const O_WRONLY: u64 = 1;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0x40;
const O_TRUNC: u64 = 0x200;
const O_APPEND: u64 = 0x400;
const MAX_FDS: usize = 32;

// ทำงานกับข้อมูลของโปรแกรมที่กำลังรัน
fn with_proc<R>(pid: u32, f: impl FnOnce(&mut Proc) -> R) -> Option<R> {
    PROCS.lock().iter_mut().find(|p| p.pid == pid).map(f)
}

// เขียนไฟล์ที่แก้แล้วกลับลงระบบไฟล์ (ตอน close หรือโปรแกรมจบ)
fn flush(file: &OpenFile) -> i64 {
    match file.handle.flush() {
        Ok(()) => 0,
        Err(e) => errno(e),
    }
}

fn set_position(pid: u32, fd: u64, pos: usize) {
    with_proc(pid, |p| if let Some(Some(f)) = p.files.get_mut(fd as usize) { f.pos = pos });
}

fn flush_all(pid: u32) {
    let files: Vec<OpenFile> = with_proc(pid, |p| p.files.iter_mut().filter_map(|f| f.take()).collect()).unwrap_or_default();
    for file in &files {
        flush(file);
    }
}

// ---------- เริ่มโปรแกรม ----------

// งาน (task) ของโปรแกรมเรียกฟังก์ชันนี้: โหลด ELF แล้วกระโดดเข้า ring 3 (ไม่กลับมาอีก ยกเว้นโหลดไม่สำเร็จ)
// size = ขนาดหน้าต่าง terminal (แถว, ช่อง) ต้องถูกตั้งแต่คำสั่งแรก: vi จองที่เก็บภาพจากค่านี้
// path = ไฟล์ที่โหลดมา (โปรแกรม Linux ถามได้ว่าตัวเองอยู่ไหน) args = บรรทัดคำสั่งที่พิมพ์ ซึ่งอาจเรียกคนละชื่อกับไฟล์
pub fn run(elf: Vec<u8>, path: String, cwd: String, args: String, size: (u16, u16)) -> String {
    let pid = tasks::current_id();
    PIPES.lock().push(Pipe { pid, output: String::new(), input: VecDeque::new(), ready: VecDeque::new(), size, typing: Vec::new(), vt: false, partial: Vec::new() });
    if crate::linux::is_linux(&elf) {
        return match crate::linux::prepare(&elf, &path, &cwd, &args) {
            Ok((space, entry, rsp)) => {
                drop((elf, path, cwd, args));
                enter(space, entry, rsp)
            }
            Err(message) => message,
        };
    }
    let (entry, space, heap_start) = match load(&elf) {
        Ok(x) => x,
        Err(message) => return String::from(message),
    };
    drop(elf);
    let mut files = Vec::new();
    files.resize_with(3, || None); // fd 0 1 2 ไม่ใช่ไฟล์
    PROCS.lock().push(Proc { pid, cwd, args, heap_start, brk: heap_start, files });
    // ABI ของ x86-64: ตอนเข้าฟังก์ชัน rsp ต้อง = 8 (mod 16) (เหมือนเพิ่งถูก call) ไม่งั้นคำสั่ง SSE แบบ movaps โดน fault
    enter(space, entry, OWN_END - 16 - 8)
}

// งานนี้กลายเป็นโปรแกรม ring 3 ตั้งแต่บรรทัดนี้ (ไม่กลับมาอีก)
fn enter(space: Arc<Space>, entry: u64, stack_top: u64) -> ! {
    let cr3 = space.cr3;
    tasks::become_user(space); // จำ address space ไว้ที่งานนี้ (scheduler สลับ CR3 ให้ทุกครั้งที่สลับงาน)
    jump(cr3, entry, stack_top)
}

// เข้า ring 3 ที่ entry ด้วยรีจิสเตอร์สะอาด (คนเรียกต้องไม่ถือของที่ต้องคืนไว้ เพราะไม่กลับมาอีก)
pub fn jump(cr3: u64, entry: u64, stack_top: u64) -> ! {
    unsafe {
        core::arch::asm!(
            "cli",
            "mov cr3, {cr3}",
            // FPU ของโปรแกรมเริ่มสะอาดแบบที่ C คาดไว้: fninit = x87 ความละเอียด 64 บิต ปิด exception ทุกตัว
            // (ค่าตอนเปิดเครื่องเปิด exception ไว้ คำสั่ง x87 แรกที่ปัดเศษจะค้าง), MXCSR 0x1F80 = ค่ามาตรฐานของ SSE
            "fninit",
            "cmp byte ptr [rip + use_xsave], 0",
            "je 2f",
            "vzeroall",       // ค่าใน ymm ของเคอร์เนลก็ห้ามรั่ว
            "2:",
            "push 0x1F80",
            "ldmxcsr [rsp]",
            "add rsp, 8",
            "push {ss}",      // เฟรมของ iretq: ss, rsp, rflags, cs, rip
            "push {rsp}",
            "push 0x202",     // rflags: เปิด interrupt
            "push {cs}",
            "push {rip}",
            // โปรแกรมที่ใช้ช่วงล่างของที่อยู่เอง: ออกทางฝั่ง MIRROR แล้วเปลี่ยนตารางหน้า (interrupts.rs)
            "swapgs",
            "mov rax, gs:[16]",
            "swapgs",
            "test rax, rax",
            "jz 5f",
            "movabs rcx, 0xFFFF800000000000",
            "add rsp, rcx",
            "lea rdx, [rip + 4f]",
            "add rdx, rcx",
            "jmp rdx",
            "4:",
            "mov cr3, rax",
            "5:",
            "xor eax, eax",   // ไม่ให้ค่าในรีจิสเตอร์ของเคอร์เนลรั่วไปถึงโปรแกรม
            "xor ebx, ebx",
            "xor ecx, ecx",
            "xor edx, edx",
            "xor esi, esi",
            "xor edi, edi",
            "xor ebp, ebp",
            "xor r8d, r8d",
            "xor r9d, r9d",
            "xor r10d, r10d",
            "xor r11d, r11d",
            "xor r12d, r12d",
            "xor r13d, r13d",
            "xor r14d, r14d",
            "xor r15d, r15d",
            "iretq",
            cr3 = in(reg) cr3,
            ss = in(reg) crate::gdt::USER_DATA_SELECTOR as u64,
            rsp = in(reg) stack_top,
            cs = in(reg) crate::gdt::USER_CODE_SELECTOR as u64,
            rip = in(reg) entry,
            options(noreturn)
        );
    }
}


// ---------- system call ----------

// เรียกจาก interrupt_dispatch (vector 0x80) interrupt ยังปิดอยู่: จดรีจิสเตอร์ไว้แล้วเปลี่ยนเฟรมให้ไป syscall_entry
pub fn trap(frame: &mut InterruptFrame, fx: *mut u8) {
    if frame.cs & 3 != 3 {
        return; // int 0x80 จากเคอร์เนลเอง: ไม่ใช่ system call
    }
    enter_kernel(frame, fx, syscall_entry);
}

// page fault ที่ที่อยู่ของโปรแกรม (vm.rs เป็นคนแก้) คืน false = ไม่ใช่เรื่องของโปรแกรม
// ห้ามแก้ใน handler: การหา RAM ต้องรอกุญแจและดิสก์ได้ แต่ handler ใช้ stack ร่วมกันทั้งคอร์ เปิด interrupt เมื่อไรถูกเขียนทับทันที
// จึงส่งต่อให้ทำบน stack ของงานเอง แบบเดียวกับ system call
pub fn trap_fault(frame: &mut InterruptFrame, fx: *mut u8, address: u64) -> bool {
    // เคอร์เนลแตะช่วงล่างของโปรแกรมผ่านที่อยู่อื่น (vm::view) ที่อยู่ล่างตรง ๆ จากเคอร์เนล = บั๊ก
    let Some(address) = (if frame.cs & 3 == 3 { Some(address) } else { vm::seen_by_program(address) }) else { return false };
    if !in_user(address, 1) {
        return false;
    }
    let error = frame.error_code;
    if frame.cs & 3 == 3 {
        // สองช่องนี้ไม่มีใครใช้แล้ว ฝากที่อยู่กับสาเหตุไปกับรีจิสเตอร์ที่จดไว้
        (frame.error_code, frame.vector) = (address, error);
        return enter_kernel(frame, fx, user_fault_entry);
    }
    // เคอร์เนลเองกำลังอ่าน/เขียนให้โปรแกรมอยู่: จดสถานะไว้บน stack ของงาน (ใต้ที่ใช้อยู่ เว้น 128 ไบต์ที่คอมไพเลอร์ใช้ได้โดยไม่บอก)
    // แก้เสร็จแล้วกลับมาทำคำสั่งเดิมซ้ำ  interrupt ปิดอยู่ = โค้ดตรงนั้นรอใครไม่ได้ ถือเป็นบั๊กของเคอร์เนล
    // ประตูปิดอยู่ (SMAP) = เคอร์เนลแตะแรมของโปรแกรมโดยไม่ได้ตั้งใจ ก็เป็นบั๊กเหมือนกัน
    if frame.rflags & 0x200 == 0 || !tasks::current_is_user() || (vm::smap() && frame.rflags & vm::DOOR == 0) {
        return false;
    }
    let size = core::mem::size_of::<KernelFault>() as u64;
    let at = (frame.rsp - 128 - size) & !63;
    if crate::paging::is_guard(at) {
        return false; // stack เต็มแล้ว ไม่มีที่จด
    }
    // SAFETY: เช็กแล้วว่ายังไม่ถึงหน้ากันชน และไม่มีใครใช้ส่วนที่ต่ำกว่า rsp - 128
    unsafe {
        let saved = at as *mut KernelFault;
        (*saved).context.frame = *frame;
        core::ptr::copy_nonoverlapping(fx, (&raw mut (*saved).context.fx) as *mut u8, crate::avx::AREA);
        (*saved).address = address;
        (*saved).error = error;
    }
    frame.rip = kernel_fault_entry as *const () as u64;
    frame.rdi = at;
    frame.rsp = at - 8;
    frame.rflags &= !vm::DOOR; // ระหว่างหา RAM มาใส่ไม่ต้องใช้ประตู กลับไปแล้วเปิดเองตาม rflags ที่จดไว้
    true
}

#[repr(C, align(64))]
struct KernelFault {
    context: Context,
    address: u64,
    error: u64,
}

extern "C" fn kernel_fault_entry(saved: &KernelFault) -> ! {
    vm::kernel_fault(saved.address, saved.error & 2 != 0);
    return_to_user(&saved.context) // กลับไปที่เคอร์เนลจุดเดิม (iretq ใช้ cs/rsp ที่จดไว้)
}

extern "C" fn user_fault_entry() -> ! {
    vm::shut_door();
    let mut context = tasks::user_context();
    let (address, error) = (context.frame.error_code, context.frame.vector);
    let Some(space) = tasks::current_space() else { tasks::end(Exit::Crashed, None) };
    let result = space.resolve(address, error & 2 != 0, error & 16 != 0, false);
    let linux = space.linux;
    drop(space);
    match result {
        Ok(()) => {}
        Err(Fault::Stopped) => tasks::end(Exit::Stopped, Some(String::from("stopped"))),
        Err(Fault::Memory) => tasks::end(Exit::Crashed, Some(String::from("out of memory"))),
        Err(why) => {
            // โปรแกรม Linux อาจตั้งฟังก์ชันรับ SIGSEGV ไว้
            if !linux || !crate::linux::memory_signal(&mut context, address, why == Fault::Bus) {
                let what = if why == Fault::Bus { "Bus error" } else { "Page fault" };
                tasks::end(Exit::Crashed, Some(alloc::format!("{} at {:#x} (rip {:#x})", what, address, context.frame.rip)));
            }
        }
    }
    if tasks::should_stop() {
        tasks::end(Exit::Stopped, Some(String::from("stopped")));
    }
    return_to_user(&context); // ทำคำสั่งเดิมซ้ำ คราวนี้มีหน้าแล้ว
}

// เปลี่ยนเฟรมให้ interrupt "กลับ" ไปที่ entry บน stack ของงานนี้เอง แทนที่จะกลับไปที่โปรแกรม
fn enter_kernel(frame: &mut InterruptFrame, fx: *mut u8, entry: extern "C" fn() -> !) -> bool {
    let Some(stack_top) = tasks::begin_syscall(frame, fx) else { return false };
    frame.rip = entry as *const () as u64;
    frame.cs = crate::gdt::CODE_SELECTOR as u64;
    frame.ss = 0;
    frame.rsp = stack_top - 8; // ตอนเข้าฟังก์ชัน rsp ต้อง = 8 (mod 16) ตาม ABI
    frame.rflags = 0x202;
    true
}

extern "C" fn syscall_entry() -> ! {
    vm::shut_door();
    let mut context = tasks::user_context();
    // เข้ามาทางไหน = พูดภาษาไหน: int 0x80 = โปรแกรมของเรา, คำสั่ง syscall = โปรแกรม Linux
    if context.frame.vector == crate::interrupts::LINUX_VECTOR {
        crate::linux::system_call(&mut context); // แก้รีจิสเตอร์เองทั้งชุดได้ (fork, signal)
    } else {
        let f = &context.frame;
        context.frame.rax = handle(f.rax, f.rdi, f.rsi, f.rdx, f.r10) as u64;
    }
    if tasks::should_stop() {
        tasks::end(Exit::Stopped, Some(String::from("stopped")));
    }
    return_to_user(&context);
}

// ช่วงที่โปรแกรมส่งมาต้องอยู่ในพื้นที่ของ user ทั้งหมด (ไม่งั้นโปรแกรมหลอกให้เคอร์เนลอ่าน/เขียนหน่วยความจำของเคอร์เนลได้)
// ที่อยู่ในพื้นที่แต่ไม่มีอะไร = ปิดโปรแกรมตรงนี้ ก่อนที่เคอร์เนลจะถือกุญแจใด ๆ
pub fn user_slice(address: u64, length: u64) -> Option<UserBytes> {
    if length > 64 << 20 || !in_user(address, length) {
        return None;
    }
    match vm::fault_in(address, length, false) {
        Ok(()) => {}
        Err(Fault::Stopped) => tasks::end(Exit::Stopped, Some(String::from("stopped"))),
        Err(_) => tasks::end(Exit::Crashed, Some(alloc::format!("Page fault: the program gave the system a bad address ({:#x})", address))),
    }
    // SAFETY: อยู่ในพื้นที่ของโปรแกรมทั้งช่วง หน้าที่หายไปทีหลังได้กลับมาเองทาง page fault (trap_fault)
    Some(unsafe { UserBytes::new(address, length) })
}

fn path_of(pid: u32, raw: &[u8]) -> Option<String> {
    // ก๊อปออกมาก่อนตรวจ: thread อื่นของโปรแกรมอาจแก้ข้อความระหว่างที่เราใช้อยู่
    let name = String::from_utf8(raw.to_vec()).ok()?;
    let cwd = with_proc(pid, |p| p.cwd.clone()).unwrap_or_default();
    Some(crate::fs::resolve(&cwd, &name))
}

fn handle(number: u64, a: u64, b: u64, c: u64, d: u64) -> i64 {
    let pid = tasks::current_process(); // ทุก thread ใช้ไฟล์/หน้าต่าง/ช่องข้อความของโปรแกรมร่วมกัน
    match number {
        0 => {
            flush_all(pid); // ไฟล์ที่ลืมปิด: บันทึกให้ (แบบ Unix ที่ปิดทุก fd ตอนโปรแกรมจบ)
            tasks::end_process(a as i32) // หยุดทุก thread ด้วย
        }
        1 => {
            let Some(bytes) = user_slice(a, b) else { return -1 };
            let copy = bytes.to_vec();
            let text = String::from_utf8_lossy(&copy);
            if let Some(p) = PIPES.lock().iter_mut().find(|p| p.pid == pid) {
                if p.output.len() < 64 * 1024 {
                    p.output.push_str(&text);
                }
            }
            b as i64
        }
        2 => {
            let Some(mut buffer) = user_slice(a, b) else { return -1 };
            let mut pipes = PIPES.lock();
            let Some(p) = pipes.iter_mut().find(|p| p.pid == pid) else { return 0 };
            let mut n = 0;
            while n < buffer.len() {
                let Some(byte) = p.input.pop_front() else { break };
                buffer[n] = byte;
                n += 1;
            }
            n as i64
        }
        3 => {
            tasks::sleep((a * crate::pic::TIMER_HZ / 1000).max(1));
            0
        }
        4 => pid as i64,
        5 => (crate::pic::ticks() * 1000 / crate::pic::TIMER_HZ) as i64,
        6 => {
            let (Some(name), Some(mut buffer)) = (user_slice(a, b).and_then(|p| path_of(pid, &p)), user_slice(c, d)) else { return -1 };
            match crate::fs::read_any(&name) {
                Ok(data) => {
                    let n = data.len().min(buffer.len());
                    buffer[..n].copy_from_slice(&data[..n]);
                    n as i64
                }
                Err(_) => -1,
            }
        }
        7 => {
            let (Some(name), Some(data)) = (user_slice(a, b).and_then(|p| path_of(pid, &p)), user_slice(c, d)) else { return -1 };
            let data = data.to_vec();
            if crate::fs::write_any(&name, &data).is_ok() { 0 } else { -1 }
        }
        8 => brk(pid, a),
        9 => {
            let Some(path) = user_slice(a, b).and_then(|p| path_of(pid, &p)) else { return -EINVAL };
            open(pid, path, c)
        }
        10 => {
            let file = with_proc(pid, |p| p.files.get_mut(a as usize).and_then(|f| f.take())).flatten();
            match file {
                Some(f) => flush(&f),
                None if a <= 2 => 0,
                None => -EBADF,
            }
        }
        11 => {
            let Some(mut buffer) = user_slice(b, c) else { return -EINVAL };
            if a == 0 {
                return read_line(pid, &mut buffer);
            }
            // หยิบไฟล์ออกมาก่อน: อ่านดิสก์อาจนาน ห้ามถือกุญแจ PROCS รอ
            let open = with_proc(pid, |p| p.files.get(a as usize).and_then(|f| f.as_ref()).filter(|f| f.readable).map(|f| (f.handle.clone(), f.pos))).flatten();
            let Some((handle, pos)) = open else { return -EBADF };
            match handle.read(pos, &mut buffer) {
                Ok(n) => {
                    set_position(pid, a, pos + n);
                    n as i64
                }
                Err(e) => errno(e),
            }
        }
        12 => {
            let Some(bytes) = user_slice(b, c) else { return -EINVAL };
            if a == 1 || a == 2 {
                return handle(1, b, c, 0, 0); // จอ = system call write เดิม
            }
            let open = with_proc(pid, |p| p.files.get(a as usize).and_then(|f| f.as_ref()).filter(|f| f.writable).map(|f| (f.handle.clone(), if f.append { None } else { Some(f.pos) }))).flatten();
            let Some((handle, pos)) = open else { return -EBADF };
            match handle.write(pos, &bytes) {
                Ok((n, end)) => {
                    set_position(pid, a, end);
                    n as i64
                }
                Err(e) => errno(e),
            }
        }
        // lseek(fd, offset, whence): 0 = จากต้นไฟล์, 1 = จากตำแหน่งปัจจุบัน, 2 = จากท้ายไฟล์
        13 => with_proc(pid, |p| match p.files.get_mut(a as usize) {
            Some(Some(f)) => {
                let base = match c {
                    0 => 0,
                    1 => f.pos as i64,
                    2 => f.handle.len() as i64,
                    _ => return -EINVAL,
                };
                let new = base + b as i64;
                if new < 0 {
                    return -EINVAL;
                }
                f.pos = new as usize;
                new
            }
            _ => -EBADF,
        })
        .unwrap_or(-EBADF),
        14 => crate::tls::unix_now() as i64, // แบบเร็ว (ไม่อ่าน RTC ทุกครั้ง)
        15 => {
            let Some(path) = user_slice(a, b).and_then(|p| path_of(pid, &p)) else { return -EINVAL };
            match crate::fs::remove_any(&path) {
                Ok(()) => 0,
                Err(e) => errno(e),
            }
        }
        16 => {
            let (Some(old), Some(new)) = (user_slice(a, b).and_then(|p| path_of(pid, &p)), user_slice(c, d).and_then(|p| path_of(pid, &p))) else {
                return -EINVAL;
            };
            match crate::fs::rename_any(&old, &new) {
                Ok(()) => 0,
                Err(e) => errno(e),
            }
        }
        17 => {
            // บรรทัดคำสั่ง: ก๊อปลง buffer คืนความยาวเต็ม (buffer เล็กไป = libc ขอใหม่)
            let Some(mut buffer) = user_slice(a, b) else { return -EINVAL };
            let args = with_proc(pid, |p| p.args.clone()).unwrap_or_default();
            let n = args.len().min(buffer.len());
            buffer[..n].copy_from_slice(&args.as_bytes()[..n]);
            args.len() as i64
        }
        // ---------- หน้าต่าง (usergfx.rs) ----------
        18 => {
            // d = ความยาวชื่อ (32 บิตล่าง) + บิต 32 = ขนาดตายตัว
            let title = user_slice(c, (d & 0xFFFF_FFFF).min(200)).map(|t| String::from_utf8_lossy(&t).into_owned()).unwrap_or_default();
            crate::usergfx::create(pid, a as i32, b as i32, &title, d >> 32 & 1 != 0)
        }
        19 => {
            // pixels = ภาพทั้งหน้าต่างของโปรแกรม (u32 ต่อจุด) ขนาดดูจาก surface ในเคอร์เนลเอง
            let area = Rect::new(c as u32 as i32, (c >> 32) as u32 as i32, d as u32 as i32, (d >> 32) as u32 as i32);
            let Some((w, h)) = crate::usergfx::size(pid, a as u32) else { return -EBADF };
            let Some(bytes) = user_slice(b, w as u64 * h as u64 * 4) else { return -EINVAL };
            if b % 4 != 0 {
                return -EINVAL;
            }
            // &[u8] → &[u32]: align_to แบ่งเป็น (ส่วนหัวที่ไม่ตรงแนว, ส่วนกลาง u32, ส่วนท้าย) ตรวจแล้วว่า b หาร 4 ลงตัว
            let (_, pixels, _) = unsafe { bytes.align_to::<u32>() };
            crate::usergfx::present(pid, a as u32, pixels, area)
        }
        20 => {
            // รอเหตุการณ์ได้ไม่เกิน d ms (0 = ไม่รอ) ระหว่างรอหลับทีละ tick ไม่กิน CPU
            let Some(mut out) = user_slice(b, core::mem::size_of::<crate::usergfx::Event>() as u64) else { return -EINVAL };
            // ปัดขึ้นเป็น tick ถัดไป: ขอรอ 1-9 ms ต้องได้หลับจริง 1 tick (ปัดลงเป็น 0 = โปรแกรมวนถามรัว ๆ กิน CPU เต็ม)
            let wake = crate::pic::ticks() + (c * crate::pic::TIMER_HZ).div_ceil(1000);
            loop {
                match crate::usergfx::next_event(pid, a as u32) {
                    Err(()) => return -EBADF,
                    Ok(Some(event)) => {
                        // ก๊อปไบต์ของ struct ลงหน่วยความจำของโปรแกรม (ขนาดเท่ากันพอดีเพราะ repr(C))
                        let raw = unsafe { core::slice::from_raw_parts(&event as *const _ as *const u8, out.len()) };
                        out.copy_from_slice(raw);
                        return 1;
                    }
                    Ok(None) if crate::pic::ticks() >= wake => return 0,
                    Ok(None) => {
                        if tasks::should_stop() {
                            tasks::end(Exit::Stopped, Some(String::from("stopped")));
                        }
                        tasks::sleep(1);
                    }
                }
            }
        }
        21 => crate::usergfx::close(pid, a as u32),
        22 => crate::usergfx::resize(pid, a as u32, b as i32, c as i32),
        23 => {
            let title = user_slice(b, c.min(200)).map(|t| String::from_utf8_lossy(&t).into_owned()).unwrap_or_default();
            crate::usergfx::set_title(pid, a as u32, &title)
        }
        24 => http_request(a, b),
        // 29 image_size(data, len) = ความกว้าง | ความสูง << 32 (อ่านแค่ส่วนหัว)
        29 => {
            let Some(data) = user_slice(a, b) else { return -EINVAL };
            match crate::image::dimensions(&data) {
                Some((w, h)) if w > 0 && h > 0 => (w as i64) | ((h as i64) << 32),
                _ => -EINVAL,
            }
        }
        // 30 image_decode(data, len, out, out_len): ถอด PNG/JPEG/BMP ด้วยตัวถอดของเคอร์เนล ลงบัฟเฟอร์ของโปรแกรม
        // พิกเซลละ 4 ไบต์แบบ 0x00RRGGBB คืน ความกว้าง | ความสูง << 32 (ทำใน task ของโปรแกรมเอง desktop ไม่สะดุด)
        30 => {
            let Some(data) = user_slice(a, b) else { return -EINVAL };
            // บิตบนสุดของ out_len = ขอความใสด้วย (ไบต์บนสุดของพิกเซล = 255 - ความทึบ)
            let (d, clear) = (d & !(1 << 63), d >> 63 != 0);
            let image = match crate::image::decode_as(&data, clear) {
                Ok(image) => image,
                Err(_) => return -EINVAL,
            };
            let bytes = image.pixels.len() as u64 * 4;
            if bytes > d || c % 4 != 0 {
                return -ERANGE;
            }
            let Some(mut out) = user_slice(c, bytes) else { return -EINVAL };
            for (chunk, pixel) in out.chunks_exact_mut(4).zip(image.pixels.iter()) {
                chunk.copy_from_slice(&pixel.to_le_bytes());
            }
            (image.width as i64) | ((image.height as i64) << 32)
        }
        28 => http_poll(pid, a as u32),
        31 => http_cancel(pid, a as u32),
        // ---------- ข้อมูลไฟล์/โฟลเดอร์ (stat, mkdir, opendir ของ libc) ----------
        25 => {
            // stat: เขียน (ขนาด u64, เป็นโฟลเดอร์ u64) ลง c
            let Some(path) = user_slice(a, b).and_then(|p| path_of(pid, &p)) else { return -EINVAL };
            let Some(mut out) = user_slice(c, 16) else { return -EINVAL };
            let (size, dir) = if path.is_empty() {
                (0usize, true)
            } else {
                let fs = crate::fs::FS.lock();
                let name = crate::fs::base_name(&path);
                match fs.list_dir(crate::fs::parent(&path)).into_iter().find(|e| e.name == name) {
                    Some(e) => (if e.is_dir { 0 } else { e.size }, e.is_dir),
                    None => return -ENOENT,
                }
            };
            out[..8].copy_from_slice(&(size as u64).to_le_bytes());
            out[8..].copy_from_slice(&(dir as u64).to_le_bytes());
            0
        }
        26 => {
            let Some(path) = user_slice(a, b).and_then(|p| path_of(pid, &p)) else { return -EINVAL };
            match crate::fs::mkdir_any(&path) {
                Ok(()) => 0,
                Err(e) => errno(e),
            }
        }
        27 => {
            // รายชื่อในโฟลเดอร์: "d" หรือ "f" + ชื่อ + \0 ต่อกันไป คืนจำนวนไบต์ (ที่ไม่พอ = -ERANGE)
            let Some(path) = user_slice(a, b).and_then(|p| path_of(pid, &p)) else { return -EINVAL };
            {
                let fs = crate::fs::FS.lock();
                if !path.is_empty() && !fs.is_dir(&path) {
                    return -ENOENT;
                }
                if let Err(e) = fs.check(&path, crate::fs::R | crate::fs::X) {
                    return errno(e);
                }
            }
            let list = crate::fs::FS.lock().list_dir(&path);
            let mut data = Vec::new();
            for e in list {
                data.push(if e.is_dir { b'd' } else { b'f' });
                data.extend_from_slice(e.name.as_bytes());
                data.push(0);
            }
            let Some(mut out) = user_slice(c, d) else { return -EINVAL };
            if data.len() > out.len() {
                return -ERANGE;
            }
            out[..data.len()].copy_from_slice(&data);
            data.len() as i64
        }
        // ---------- thread (ใช้ผ่าน pthread ใน libc) ----------
        // 32 thread_create(ตาราง u64 5 ช่อง: entry, stack, argument, tls, tid) คืนหมายเลข thread
        // tid = ที่อยู่ u32 ที่เคอร์เนลเขียนหมายเลขลงไปตอนสร้าง และเขียน 0 + ปลุกคนรอตอน thread จบ
        32 => {
            let Some(raw) = user_slice(a, 40) else { return -EINVAL };
            let raw = raw.to_vec();
            let v = |i: usize| u64_at(&raw, i * 8);
            if !in_user(v(0), 1) || !in_user(v(1), 0) || !in_user(v(3), 8) || v(4) % 4 != 0 || user_slice(v(4), 4).is_none() {
                return -EINVAL;
            }
            let new = tasks::NewThread { entry: v(0), stack: v(1), argument: v(2), fs_base: v(3), clear_tid: v(4) };
            // ใส่ค่าที่ไม่ใช่ 0 ก่อนสร้าง: thread อาจจบ (เขียน 0) ก่อนที่เราจะได้หมายเลขกลับมา
            if !vm::poke(v(4), 1) {
                return -EINVAL;
            }
            match tasks::spawn_thread(new) {
                Ok(id) => id as i64,
                Err(tasks::ThreadError::Full) => -EAGAIN,
                Err(tasks::ThreadError::NoMemory) => -ENOMEM,
            }
        }
        33 => {
            if tasks::current_id() == pid {
                return -EINVAL; // thread แรกต้องใช้ exit
            }
            tasks::end_thread()
        }
        // 34 futex_wait(address, expected, ms) ms = u64::MAX คือรอไม่จำกัด
        34 => {
            if a % 4 != 0 || user_slice(a, 4).is_none() {
                return -EINVAL;
            }
            let ticks = c.checked_mul(crate::pic::TIMER_HZ).map(|t| t.div_ceil(1000));
            let until = ticks.map_or(u64::MAX, |t| (crate::pic::ticks() + 1).saturating_add(t));
            match tasks::futex_wait(a, (pid, a), b as u32, until) {
                tasks::FutexWait::Woken => 0,
                tasks::FutexWait::Changed => -EAGAIN,
                tasks::FutexWait::TimedOut => -ETIMEDOUT,
                tasks::FutexWait::Signal | tasks::FutexWait::Stopped => -EINTR,
            }
        }
        35 => tasks::futex_wake((pid, a), b as usize) as i64,
        36 => {
            if !in_user(a, 8) {
                return -EINVAL; // ค่าที่ CPU ไม่ยอมรับจะทำให้ wrmsr เกิด exception ในเคอร์เนล
            }
            tasks::set_fs_base(a);
            0
        }
        37 => tasks::current_id() as i64,
        38 => tasks::thread_count() as i64,
        39 => {
            tasks::yield_now();
            0
        }
        40 => tasks::cores() as i64,
        // ---------- ผู้ใช้และสิทธิ์ ----------
        41 => {
            let cred = tasks::cred();
            (cred.uid as i64) | ((cred.gid as i64) << 32)
        }
        42 | 43 => {
            // 42 chmod(path, len, mode), 43 chown(path, len, uid | gid << 32) ค่า u32::MAX = ไม่เปลี่ยน
            let Some(path) = user_slice(a, b).and_then(|p| path_of(pid, &p)) else { return -EINVAL };
            let mut fs = crate::fs::FS.lock();
            let result = if number == 42 {
                fs.chmod(&path, c as u16)
            } else {
                fs.stat(&path).and_then(|e| {
                    let keep = |new: u32, old: u32| if new == u32::MAX { old } else { new };
                    fs.chown(&path, keep(c as u32, e.meta.uid), keep((c >> 32) as u32, e.meta.gid))
                })
            };
            result.map_or_else(errno, |_| 0)
        }
        44 => {
            // stat แบบเต็ม: เขียน u64 5 ช่องลง c = ขนาด, เป็นโฟลเดอร์, mode, uid, gid
            let Some(path) = user_slice(a, b).and_then(|p| path_of(pid, &p)) else { return -EINVAL };
            let Some(mut out) = user_slice(c, 40) else { return -EINVAL };
            let found = crate::fs::FS.lock().stat(&path);
            match found {
                Ok(e) => {
                    let values = [e.size as u64, e.is_dir as u64, e.meta.mode as u64, e.meta.uid as u64, e.meta.gid as u64];
                    for (chunk, v) in out.chunks_exact_mut(8).zip(values) {
                        chunk.copy_from_slice(&v.to_le_bytes());
                    }
                    0
                }
                Err(e) => errno(e),
            }
        }
        45 => {
            // ชื่อผู้ใช้ + \0 + บ้าน (/home/ชื่อ) ให้ getenv("USER") / getenv("HOME") ของ libc
            let Some(mut out) = user_slice(a, b) else { return -EINVAL };
            let Some(user) = crate::users::by_uid(tasks::cred().uid) else { return -ENOENT };
            let text = format!("{}\0/{}", user.name, user.home);
            if text.len() > out.len() {
                return -ERANGE;
            }
            out[..text.len()].copy_from_slice(text.as_bytes());
            text.len() as i64
        }
        // ---------- เสียง (audio.rs) ----------
        // 46 audio_open(rate, channels) คืนหมายเลขสาย
        46 => {
            let name = with_proc(pid, |p| String::from(p.args.split_whitespace().next().map_or("program", crate::fs::base_name))).unwrap_or_default();
            match crate::audio::open(&name, a.min(u32::MAX as u64) as u32, b.min(9) as usize, pid) {
                Some(id) => id as i64,
                None if !crate::audio::ready() => -ENODEV,
                None => -EINVAL,
            }
        }
        // 47 audio_write(สาย, ตัวเลข i16, กี่ไบต์) รอจนใส่ได้หมด
        47 => {
            if !crate::audio::owned(a as u32, pid) {
                return -EBADF;
            }
            let Some(bytes) = user_slice(b, c) else { return -EINVAL };
            let mut block = [0i16; 2048]; // ก๊อปออกมาก่อน: ห้ามแตะหน่วยความจำโปรแกรมขณะถือกุญแจของตัวผสมเสียง
            for part in bytes[..bytes.len() & !1].chunks(4096) {
                for (s, b) in block.iter_mut().zip(part.chunks_exact(2)) {
                    *s = i16::from_le_bytes([b[0], b[1]]);
                }
                if !crate::audio::write_all(a as u32, &block[..part.len() / 2]) {
                    return -EINTR;
                }
            }
            c as i64
        }
        // 48 audio_control(สาย, คำสั่ง, ค่า): 0 ปิดทันที, 1 เล่นที่ค้างให้หมดแล้วปิด, 2 หยุด/เล่นต่อ, 3 ความดัง 0-100,
        //    4 เหลือกี่เฟรมที่ยังไม่ได้เล่น, 5 ทิ้งที่ค้าง
        48 => {
            let id = a as u32;
            if !crate::audio::owned(id, pid) {
                return -EBADF;
            }
            match b {
                0 => crate::audio::close(id),
                1 => {
                    crate::audio::finish(id);
                    while crate::audio::exists(id) && !tasks::should_stop() {
                        tasks::sleep(2);
                    }
                }
                2 => crate::audio::set_paused(id, c != 0),
                3 => crate::audio::set_stream_volume(id, c.min(100) as u8),
                4 => return crate::audio::queued(id) as i64,
                5 => crate::audio::flush(id),
                _ => return -EINVAL,
            }
            0
        }
        // 49 font(ที่เก็บ, กี่ไบต์) ข้อมูลฟอนต์เรียบของระบบ (smooth.rs) คืนขนาดทั้งหมด หรือ 0 = ผู้ใช้เลือกฟอนต์พิกเซล
        // ที่เก็บเล็กเกินไป (เช่น 0) = ไม่ก๊อป แค่บอกขนาด: แอปถามซ้ำเป็นระยะได้ถูก ๆ ว่าผู้ใช้เปลี่ยนใจไหม
        49 => {
            if !crate::smooth::on() {
                return 0;
            }
            let font = crate::letters::data();
            if b as usize >= font.len() {
                let Some(mut out) = user_slice(a, font.len() as u64) else { return -EINVAL };
                out.copy_from_slice(font);
            }
            font.len() as i64
        }
        // theme() -> 0 = มืด, 1 = สว่าง (แอปวาดตัวเองให้เข้ากับระบบ)
        50 => crate::theme::light() as i64,
        51 => {
            let Some(text) = user_slice(b, c.min(4096)) else { return -EINVAL };
            crate::usergfx::set_menus(pid, a as u32, &String::from_utf8_lossy(&text))
        }
        // download(ตาราง): ดูที่ downloads.rs
        53 => {
            let Some(raw) = user_slice(a, 64) else { return -EINVAL };
            let v: Vec<u64> = raw.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect();
            let text = |i: usize, most: u64| if v[i + 1] == 0 { Some(String::new()) } else { user_slice(v[i], v[i + 1].min(most)).map(|b| String::from_utf8_lossy(&b).into_owned()) };
            let (Some(url), Some(headers), Some(name)) = (text(0, 8192), text(2, 65536), text(4, 1024)) else { return -EINVAL };
            let data = match v[6] {
                0 => None,
                at => match user_slice(at, v[7].min(crate::fs::MAX_WHOLE as u64)) {
                    Some(b) => Some(b.to_vec()),
                    None => return -EINVAL,
                },
            };
            crate::downloads::request(url, headers, name, data)
        }
        // random(buffer, bytes): เลขสุ่มที่เดาไม่ได้ (random.rs) เช่น crypto.getRandomValues ของเว็บ
        54 => {
            let Some(mut out) = user_slice(a, b.min(1 << 20)) else { return -EINVAL };
            crate::random::fill(&mut out);
            0
        }
        // media(งาน | เลขวิดีโอ << 8, ...): วิดีโอในหน้าเว็บ (media.rs)
        55 => media_call(pid, a & 0xFF, (a >> 8) as u32, b, c, d),
        // clipboard(buffer, bytes, 0 = อ่าน / 1 = เขียน): อ่านคืนความยาวทั้งหมด ก๊อปให้เมื่อ buffer พอ
        52 if c == 1 => {
            let Some(text) = user_slice(a, b.min(1 << 20)) else { return -EINVAL };
            crate::clipboard::set(&String::from_utf8_lossy(&text));
            0
        }
        52 => {
            let text = crate::clipboard::get();
            if b as usize >= text.len() && !text.is_empty() {
                let Some(mut out) = user_slice(a, text.len() as u64) else { return -EINVAL };
                out.copy_from_slice(text.as_bytes());
            }
            text.len() as i64
        }
        _ => -1, // ไม่รู้จักบริการนี้
    }
}

// system call 55: งานย่อยเรียงตาม enum ใน user/libc/include/myos.h (MYOS_MEDIA_...)
fn media_call(pid: u32, what: u64, id: u32, b: u64, c: u64, d: u64) -> i64 {
    use crate::media::{self, Media};
    let table = |at: u64, n: u64| user_slice(at, n * 8).map(|raw| raw.chunks_exact(8).map(|b| u64::from_le_bytes(b.try_into().unwrap())).collect::<Vec<u64>>());
    if what <= 1 {
        let opened = if what == 1 {
            Media::open_live(pid)
        } else {
            let Some(v) = table(b, 4) else { return -EINVAL };
            let text = |at: u64, n: u64| if n == 0 { Some(String::new()) } else { user_slice(at, n.min(16384)).map(|b| String::from_utf8_lossy(&b).into_owned()) };
            let (Some(url), Some(headers)) = (text(v[0], v[1]), text(v[2], v[3])) else { return -EINVAL };
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return -EINVAL;
            }
            Media::open_url(&url, &headers, pid)
        };
        return match opened.ok().and_then(media::add) {
            Some(id) => id as i64,
            None => -EAGAIN,
        };
    }
    let Some(m) = media::find(id, pid) else { return -EBADF };
    match what {
        2 => {
            media::remove(id, pid);
            0
        }
        3 => {
            m.play(b != 0);
            0
        }
        4 => {
            m.go(b as i64);
            0
        }
        5 => {
            m.set_volume(b.min(100) as u32);
            0
        }
        6 => {
            let status = m.status();
            let Some(mut out) = user_slice(b, 80) else { return -EINVAL };
            for (o, v) in out.chunks_exact_mut(8).zip(status) {
                o.copy_from_slice(&v.to_le_bytes());
            }
            0
        }
        // ภาพล่าสุด 0x00RRGGBB คืน กว้าง << 32 | สูง
        7 => {
            let Some(s) = m.shown() else { return 0 };
            let bytes = s.pixels.len() as u64 * 4;
            if bytes > c {
                return -ERANGE;
            }
            let Some(mut out) = user_slice(b, bytes) else { return -EINVAL };
            for (o, p) in out.chunks_exact_mut(4).zip(&s.pixels) {
                o.copy_from_slice(&p.to_le_bytes());
            }
            (s.w as i64) << 32 | s.h as i64
        }
        // ตาราง: สายข้อมูล, ที่อยู่, ยาว, เลื่อนเวลา, ตั้งแต่, ถึง (ไมโครวินาที)
        8 => {
            let Some(v) = table(b, 6) else { return -EINVAL };
            if v[2] > 128 << 20 {
                return -EINVAL;
            }
            let Some(data) = user_slice(v[1], v[2]) else { return -EINVAL };
            media::append(id, pid, v[0] as usize, &data, v[3] as i64, v[4] as i64, v[5] as i64) as i64
        }
        9 => {
            m.remove(b as usize, c as i64, d as i64);
            0
        }
        // ช่วงที่มีของแล้ว คืนจำนวนช่วง
        10 => {
            let ranges = m.buffered(b as usize);
            let n = ranges.len().min(d.min(256) as usize);
            if n > 0 {
                let Some(mut out) = user_slice(c, n as u64 * 16) else { return -EINVAL };
                for (o, r) in out.chunks_exact_mut(16).zip(&ranges) {
                    o[..8].copy_from_slice(&r.0.to_le_bytes());
                    o[8..].copy_from_slice(&r.1.to_le_bytes());
                }
            }
            n as i64
        }
        11 => {
            m.set_box(b as usize, c as usize);
            0
        }
        12 => {
            m.set_full(b != 0);
            0
        }
        13 => {
            m.set_length(b as i64);
            0
        }
        // เหตุที่เล่นไม่ได้
        14 => {
            let Some(Err(why)) = m.about() else { return 0 };
            let n = why.len().min(c as usize);
            let Some(mut out) = user_slice(b, n as u64) else { return -EINVAL };
            out.copy_from_slice(&why.as_bytes()[..n]);
            n as i64
        }
        _ => -EINVAL,
    }
}

// system call 24: ขอเว็บผ่าน HTTP/HTTPS ของเคอร์เนล (http.rs + tls.rs) แทนการให้โปรแกรมทำ TCP/TLS เอง
// โปรแกรมส่ง pointer ไปที่ตาราง u64 8 ช่อง: method, ยาว, url, ยาว, หัวเพิ่ม, ยาว, ข้อมูล (POST), ยาว
// (ช่องข้อมูล pointer 0 = ไม่มี) บิต 0 ของ flags (ตัวที่ 2 ของ syscall) = ตาม redirect ให้
// ผลลัพธ์ = fd ที่อ่านได้เหมือนไฟล์: หน้าตาเหมือนคำตอบ HTTP จริง (บรรทัดสถานะ, หัว, บรรทัดว่าง, เนื้อหา)
// มีหัว X-Final-Url = ที่อยู่สุดท้าย และถ้าเชื่อมต่อไม่ได้ สถานะ = 0 ตามด้วยข้อความบอกสาเหตุ
// โปรแกรมรอในงานของตัวเอง desktop ไม่ค้าง (Ctrl+C ยังหยุดได้เพราะ net.rs เช็ก should_stop)
// บิต 1 ของ flags = แบบไม่รอ (async): เคอร์เนลทำในงานเบื้องหลัง "fetch" แล้วคืนเลขงานทันที
// โปรแกรมถามผลด้วย syscall 28 (http_poll) เป็นระยะ ระหว่างนั้นวาดจอ/รับเมาส์ต่อได้ และโหลดหลายอย่างพร้อมกันได้
// (รูปในหน้าเว็บ CSS ฯลฯ) จำกัด MAX_FETCHES งานพร้อมกันทั้งระบบ เกินคืน -EAGAIN ให้ลองใหม่ทีหลัง
fn http_request(table: u64, flags: u64) -> i64 {
    let follow = flags & 1 != 0;
    let pid = tasks::current_process();
    let Some(raw) = user_slice(table, 64) else { return -EINVAL };
    let mut v = [0u64; 8];
    for (i, x) in v.iter_mut().enumerate() {
        *x = u64::from_le_bytes(raw[i * 8..i * 8 + 8].try_into().unwrap());
    }
    let text = |ptr: u64, len: u64| -> Option<String> {
        if len == 0 {
            return Some(String::new());
        }
        user_slice(ptr, len).and_then(|b| String::from_utf8(b.to_vec()).ok())
    };
    let (Some(method), Some(url), Some(headers)) = (text(v[0], v[1].min(16)), text(v[2], v[3].min(8192)), text(v[4], v[5].min(65536)))
    else {
        return -EINVAL;
    };
    let body: Option<Vec<u8>> = if v[6] == 0 {
        None
    } else {
        match user_slice(v[6], v[7]) {
            Some(b) => Some(b.to_vec()), // ก๊อปออกมาก่อน: ระหว่างรอเน็ตไม่ถือ pointer ของโปรแกรมไว้
            None => return -EINVAL,
        }
    };
    let method = if method.is_empty() { String::from("GET") } else { method.to_ascii_uppercase() };
    if flags & 2 != 0 {
        let mut fetches = FETCHES.lock();
        if fetches.iter().filter(|f| f.result.is_none()).count() >= MAX_FETCHES {
            return -EAGAIN;
        }
        let id = NEXT_FETCH.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        fetches.push(Fetch { id, pid, task: None, result: None });
        drop(fetches);
        let spawned = tasks::spawn("fetch", true, move || {
            let started = crate::pic::ticks();
            let data = http_answer(&method, &url, &headers, body.as_deref(), follow);
            // บันทึกลง serial ไว้ดูว่าแต่ละไฟล์ใช้เวลาเท่าไร (ช่วยหาจุดช้าของเว็บเบราว์เซอร์)
            serial_println!("fetch {} {} bytes {} ms", url, data.len(), (crate::pic::ticks() - started) * 10);
            // โปรแกรมจบไปแล้ว = ไม่มีช่องรอ ทิ้งผลไปเฉย ๆ
            if let Some(f) = FETCHES.lock().iter_mut().find(|f| f.id == id) {
                f.result = Some(data);
            }
            String::new()
        });
        let Some(task) = spawned else {
            FETCHES.lock().retain(|f| f.id != id);
            return -EAGAIN; // งานเต็มทั้งระบบ
        };
        // ผลส่งกลับทาง FETCHES ไม่มีใครเรียก collect: บอก scheduler ว่าจบแล้วล้างช่องงานทิ้งได้เลย
        // (ไม่งั้นงาน "done" ค้างเต็มตาราง แล้วโหลดอะไรต่อไม่ได้อีก)
        tasks::release(task);
        if let Some(f) = FETCHES.lock().iter_mut().find(|f| f.id == id) {
            f.task = Some(task);
        }
        return id as i64;
    }
    let data = http_answer(&method, &url, &headers, body.as_deref(), follow);
    if tasks::should_stop() {
        tasks::end(Exit::Stopped, Some(String::from("stopped")));
    }
    let file = OpenFile { handle: Arc::new(crate::fs::Handle::text(data)), pos: 0, readable: true, writable: false, append: false };
    add_file(pid, file)
}

struct Fetch {
    id: u32,
    pid: u32,
    task: Option<u32>, // งานเบื้องหลังที่กำลังโหลด (ใช้สั่งหยุดตอนยกเลิก)
    result: Option<Vec<u8>>,
}
static FETCHES: SpinLock<Vec<Fetch>> = SpinLock::new(Vec::new());
static NEXT_FETCH: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
const MAX_FETCHES: usize = 6; // โหลดพร้อมกันมากกว่านี้เว็บไม่เร็วขึ้น แต่กิน stack 512 KiB ต่องาน

// syscall 28: งานโหลดเสร็จหรือยัง เสร็จ = คืน fd ของผล (แบบเดียวกับแบบรอ), ยัง = -EAGAIN
// 31 http_cancel(id): เลิกโหลด (เช่นผู้ใช้เปลี่ยนหน้า) หยุดงานเบื้องหลังทันที ช่องโหลดว่างให้คำขอใหม่
fn http_cancel(pid: u32, id: u32) -> i64 {
    let mut fetches = FETCHES.lock();
    let Some(i) = fetches.iter().position(|f| f.id == id && f.pid == pid) else { return -EBADF };
    let fetch = fetches.remove(i);
    drop(fetches);
    if fetch.result.is_none() {
        if let Some(task) = fetch.task {
            let _ = tasks::stop(task); // งานเช็ก should_stop ระหว่างรอเน็ต แล้วจบเอง
        }
    }
    0
}

fn http_poll(pid: u32, id: u32) -> i64 {
    let mut fetches = FETCHES.lock();
    let Some(i) = fetches.iter().position(|f| f.id == id && f.pid == pid) else { return -EBADF };
    if fetches[i].result.is_none() {
        return -EAGAIN;
    }
    let data = fetches.remove(i).result.unwrap_or_default();
    drop(fetches);
    let file = OpenFile { handle: Arc::new(crate::fs::Handle::text(data)), pos: 0, readable: true, writable: false, append: false };
    add_file(pid, file)
}

// ขอเว็บ แล้วจัดผลเป็นข้อความแบบคำตอบ HTTP (บรรทัดสถานะ, หัว, บรรทัดว่าง, เนื้อหา)
fn http_answer(method: &str, url: &str, headers: &str, body: Option<&[u8]>, follow: bool) -> Vec<u8> {
    let mut data = Vec::new();
    match crate::http::request(method, url, headers, body, follow) {
        Ok(r) => {
            data.extend_from_slice(format!("HTTP/1.1 {} {}\r\nX-Final-Url: {}\r\n", r.status, r.reason, r.url).as_bytes());
            for (name, value) in &r.headers {
                data.extend_from_slice(format!("{}: {}\r\n", name, value).as_bytes());
            }
            if r.truncated {
                data.extend_from_slice(b"X-Truncated: 1\r\n"); // มาไม่ครบ: ไฟล์แบบนี้ให้โหลดลงดิสก์ด้วย system call 53
            }
            data.extend_from_slice(b"\r\n");
            data.extend_from_slice(&r.body);
        }
        Err(e) => {
            let e = e.replace(['\r', '\n'], " ");
            data.extend_from_slice(format!("HTTP/1.1 0 {}\r\nX-Final-Url: {}\r\n\r\n", e, url).as_bytes());
        }
    }
    data
}

// brk: ย้ายท้าย heap ไปที่ address (0 = แค่ถาม) คืนท้าย heap ใหม่ ทำไม่ได้ = คืนค่าเดิม (แบบ Linux)
// แค่จดช่วงไว้ ได้ RAM ตอนแตะ
fn brk(pid: u32, address: u64) -> i64 {
    let Some((start, old)) = with_proc(pid, |p| (p.heap_start, p.brk)) else { return -ENOMEM };
    if address < start || address > OWN_END - STACK_GUARD {
        return old as i64;
    }
    let (from, to) = ((old + 0xFFF) & !0xFFF, (address + 0xFFF) & !0xFFF);
    if let Some(space) = tasks::current_space() {
        space.with(|m| if to > from { m.insert(from, Region::memory(to, READ | WRITE)) } else { m.unmap(to, from) });
    }
    with_proc(pid, |p| p.brk = address);
    address as i64
}

fn open(pid: u32, path: String, flags: u64) -> i64 {
    let mode = flags & O_ACCMODE;
    let (readable, writable) = (mode != O_WRONLY, mode == O_WRONLY || mode == O_RDWR);
    if crate::fs::FS.lock().is_dir(&path) {
        return -EISDIR;
    }
    let exists = crate::fs::FS.lock().stat(&path).is_ok();
    // ตรวจสิทธิ์ตั้งแต่เปิด (ไม่งั้นโปรแกรมจะรู้ว่าทำไม่ได้ตอนปิดไฟล์ ซึ่งสายไป)
    for (wanted, right) in [(readable, crate::fs::R), (writable, crate::fs::W)] {
        match crate::fs::FS.lock().check(&path, right) {
            Err(e) if wanted && exists => return errno(e),
            _ => {}
        }
    }
    if writable && (flags & O_TRUNC != 0 || !exists && flags & O_CREAT != 0) {
        if let Err(e) = crate::fs::write_any(&path, &[]) {
            return errno(e);
        }
    }
    let file = match crate::fs::open_handle(&path) {
        Ok(handle) => OpenFile { handle: Arc::new(handle), pos: 0, readable, writable, append: flags & O_APPEND != 0 },
        Err(e) => return errno(e),
    };
    add_file(pid, file)
}

// ใส่ไฟล์ที่เปิดแล้วลงช่อง fd ว่างช่องแรก (0-2 จองไว้ให้ stdin/stdout/stderr)
fn add_file(pid: u32, file: OpenFile) -> i64 {
    with_proc(pid, |p| {
        let fd = match p.files.iter().skip(3).position(|f| f.is_none()) {
            Some(i) => i + 3,
            None if p.files.len() < MAX_FDS => {
                p.files.push(None);
                p.files.len() - 1
            }
            None => return -EMFILE,
        };
        p.files[fd] = Some(file);
        fd as i64
    })
    .unwrap_or(-EBADF)
}

// อ่านแป้นพิมพ์ทีละบรรทัดแบบ terminal ของ Unix ("cooked mode"): พิมพ์อะไรขึ้นจอ (echo), Backspace ลบ,
// ได้บรรทัดครบ (Enter) ค่อยส่งให้โปรแกรม ระหว่างรอหลับไปก่อน ไม่กิน CPU
// (terminal ส่งแต่ละตัวอักษรมาทั้งตัว ไทย 3 ไบต์มาพร้อมกัน จึงแปลงเป็นข้อความได้ทันที)
fn read_line(pid: u32, buffer: &mut [u8]) -> i64 {
    loop {
        let seen = tasks::event_count();
        if let Some(n) = try_line(pid, buffer, true) {
            return n;
        }
        if tasks::should_stop() {
            tasks::end(Exit::Stopped, Some(String::from("stopped")));
        }
        tasks::wait_event(seen, u64::MAX);
    }
}

// เอาแป้นที่กดแล้วมาประกอบเป็นบรรทัด None = ยังไม่ครบ, Some(0) = กด Ctrl+D (จบการพิมพ์)
pub fn try_line(pid: u32, buffer: &mut [u8], show: bool) -> Option<i64> {
    let mut pipes = PIPES.lock();
    let p = pipes.iter_mut().find(|p| p.pid == pid)?;
    let mut echo: Vec<u8> = Vec::new();
    let mut end = false;
    while p.ready.is_empty() && !end {
        let Some(byte) = p.input.pop_front() else { break };
        match byte {
            8 | 127 => {
                // ลบทั้งตัวอักษร: ไบต์ต่อท้ายของ UTF-8 ขึ้นต้นด้วยบิต 10 ลบจนถึงไบต์แรกของตัว
                let mut removed = false;
                while let Some(b) = p.typing.pop() {
                    removed = true;
                    if b & 0xC0 != 0x80 {
                        break;
                    }
                }
                if removed {
                    // ของเรา: \u{8} = ถอยลบหนึ่งช่อง, แบบ VT100: ถอยอย่างเดียว ต้องพิมพ์ช่องว่างทับเอง
                    echo.extend_from_slice(if p.vt { b"\x08 \x08" } else { b"\x08" });
                }
            }
            b'\r' | b'\n' => {
                p.typing.push(b'\n');
                echo.extend_from_slice(if p.vt { b"\r\n" } else { b"\n" }); // VT100: \n ลงแถวอย่างเดียว
                p.ready.extend(p.typing.drain(..));
            }
            4 => {
                end = p.typing.is_empty();
                p.ready.extend(p.typing.drain(..));
            }
            _ if p.typing.len() < 4096 && (byte >= 32 || byte == b'\t') => {
                p.typing.push(byte);
                echo.push(byte);
            }
            _ => {}
        }
    }
    if show && !echo.is_empty() && p.output.len() < 64 * 1024 {
        p.output.push_str(&String::from_utf8_lossy(&echo));
    }
    if end {
        return Some(0);
    }
    let n = p.ready.len().min(buffer.len());
    buffer.iter_mut().zip(p.ready.drain(..n)).for_each(|(o, b)| *o = b);
    (n > 0).then_some(n as i64)
}

// คืนรีจิสเตอร์ทั้งหมดของโปรแกรมแล้วกลับ ring 3 (ลำดับใน InterruptFrame = ลำดับที่ stub ของ interrupt push ไว้)
fn return_to_user(context: &Context) -> ! {
    unsafe {
        core::arch::asm!(
            "cli",
            "cmp byte ptr [rip + use_xsave], 0",
            "je 2f",
            "xor edx, edx",
            "mov eax, 7",
            "xrstor [rcx]",
            "jmp 3f",
            "2:",
            "fxrstor [rcx]",
            "3:",
            "cmp dword ptr [rip + low_programs], 0",
            "je 5f",
            "test byte ptr [rsi + 144], 3",
            "jz 5f",
            "swapgs",
            "mov rax, gs:[16]",
            "swapgs",
            "test rax, rax",
            "jz 5f",
            "movabs rcx, 0xFFFF800000000000",
            "add rsi, rcx",
            "lea rdx, [rip + 4f]",
            "add rdx, rcx",
            "jmp rdx",
            "4:",
            "mov cr3, rax",
            "5:",
            "mov rsp, rsi",
            "pop r15", "pop r14", "pop r13", "pop r12", "pop r11", "pop r10", "pop r9", "pop r8",
            "pop rdi", "pop rsi", "pop rbp", "pop rbx", "pop rdx", "pop rcx", "pop rax",
            "add rsp, 16",
            "iretq",
            in("rcx") context.fx.as_ptr(),
            in("rsi") &context.frame as *const InterruptFrame,
            options(noreturn)
        );
    }
}

// โปรแกรมที่มากับ OS (build.ps1 คอมไพล์จาก user/ แล้วฝังไว้ในเคอร์เนล)
pub const BUILT_IN: &[(&str, &[u8])] = &[
    ("hello", include_bytes!("../user/out/hello.elf")),
    ("count", include_bytes!("../user/out/count.elf")),
    ("segv", include_bytes!("../user/out/crash.elf")),
    ("loop", include_bytes!("../user/out/spinner.elf")),
    // โปรแกรมภาษา C (คอมไพล์ด้วย clang + ไลบรารี C ของเราเอง user/libc ผ่าน tools/build_c.py)
];
