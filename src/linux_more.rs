// linux_more.rs — system call ที่เหลือที่โปรแกรมจากดิสโทร Linux ทั่วไป (glibc) ใช้ (ส่วนหนึ่งของ linux.rs)
//
// แนวคิด OS:
// - Unix ชอบให้ทุกอย่างเป็น fd: นาฬิกาปลุก (timerfd), signal (signalfd), "โปรแกรมหมายเลขนี้" (pidfd) พอเป็น fd แล้ว
//   โปรแกรมรอทุกเรื่องพร้อมกันได้ด้วย epoll ตัวเดียว ไม่ต้องมี thread แยกไว้รอทีละอย่าง
// - กฎของไฟล์นี้: อะไรที่ยังทำไม่ได้ต้องตอบว่า "ไม่ได้" (EINVAL/EPERM/ENOSYS) โดยเฉพาะเรื่องความปลอดภัย เช่น
//   seccomp และ namespace ห้ามตอบว่าสำเร็จเฉย ๆ เพราะโปรแกรมจะเชื่อว่าตัวเองถูกขังไว้แล้วทั้งที่ไม่ได้ขัง

use super::*;

// ---------- timerfd ----------

pub struct Timer {
    clock: u64,
    next: u64, // จะดังเมื่อไร (นาโนวินาทีบนนาฬิกาที่เดินตลอด) 0 = ไม่ได้ตั้ง
    every: u64,
    pub set: u32, // ถูกตั้งกี่ครั้ง
}

impl Timer {
    // ดังไปแล้วกี่ครั้งตั้งแต่อ่านครั้งก่อน
    pub fn rings(&self) -> u64 {
        let now = crate::pic::nanoseconds();
        match (self.next, self.every) {
            (0, _) => 0,
            (next, _) if now < next => 0,
            (_, 0) => 1,
            (next, every) => 1 + (now - next) / every,
        }
    }

    fn take(&mut self) -> u64 {
        let n = self.rings();
        if n > 0 {
            self.next = if self.every == 0 { 0 } else { self.next + n * self.every };
        }
        n
    }

    // tick ที่คนรอควรตื่นมาดู
    pub fn wake_at(&self) -> u64 {
        if self.next == 0 { u64::MAX } else { self.next.div_ceil(1_000_000_000 / TIMER_HZ) }
    }
}

pub fn read_timer(fd: u64, timer: &SpinLock<Timer>, nonblocking: bool) -> Result<u64, i64> {
    let _ = fd;
    loop {
        let seen = tasks::event_count();
        let (n, wake) = { let mut t = timer.lock(); (t.take(), t.wake_at()) };
        if n > 0 {
            return Ok(n);
        }
        if nonblocking {
            return Err(-EAGAIN);
        }
        wait_on(seen, wake, tasks::bell(timer, 0))?;
    }
}

// เวลาแบบ timespec → นาโนวินาที
fn nanos(address: u64) -> Result<u64, i64> {
    let b = user_slice(address, 16).ok_or(-EFAULT)?;
    let (s, n) = (u64_at(&b, 0).unwrap_or(0), u64_at(&b, 8).unwrap_or(0));
    if n >= 1_000_000_000 || s > i64::MAX as u64 {
        return Err(-EINVAL);
    }
    Ok(s.saturating_mul(1_000_000_000).saturating_add(n))
}

fn split(ns: u64) -> [u64; 2] {
    [ns / 1_000_000_000, ns % 1_000_000_000]
}

// ตอนนี้ของนาฬิกานั้นห่างจากนาฬิกาที่เดินตลอดเท่าไร
fn offset(clock_id: u64) -> u64 {
    if matches!(clock_id, 0 | 8 | 11) { clock(0).map_or(0, |(s, n)| (s * 1_000_000_000 + n).saturating_sub(crate::pic::nanoseconds())) } else { 0 }
}

fn timer_of(fd: u64) -> Result<Arc<SpinLock<Timer>>, i64> {
    match object(fd) {
        Some(Object::Timer(t)) => Ok(t),
        Some(_) => Err(-EINVAL),
        None => Err(-EBADF),
    }
}

fn timer_state(t: &Timer) -> [u64; 4] {
    let left = match t.next {
        0 => 0,
        next => {
            let now = crate::pic::nanoseconds();
            let next = if next <= now && t.every > 0 { next + (1 + (now - next) / t.every) * t.every } else { next };
            next.saturating_sub(now).max(1)
        }
    };
    let ([a, b], [c, d]) = (split(t.every), split(left));
    [a, b, c, d]
}

fn set_timer(fd: u64, flags: u64, new: u64, old: u64) -> Result<i64, i64> {
    let timer = timer_of(fd)?;
    let (every, first) = (nanos(new)?, nanos(new + 16)?);
    let mut t = timer.lock();
    let before = timer_state(&t);
    let now = crate::pic::nanoseconds();
    t.next = match first {
        0 => 0,
        _ if flags & 1 != 0 => first.saturating_sub(offset(t.clock)).max(1), // จุดบนนาฬิกา
        _ => now.saturating_add(first),
    };
    t.every = every;
    t.set = t.set.wrapping_add(1);
    drop(t);
    tasks::ring(tasks::bell(Arc::as_ptr(&timer), 0)); // คนที่รออยู่ต้องคิดเวลาตื่นใหม่
    Ok(if old == 0 { 0 } else { put(old, &words(&before)) })
}

// ---------- signal ที่โปรแกรมมาอ่านเอง ----------

// หยิบ signal ที่มาถึงแล้วและอยู่ในชุดนี้ออกมาหนึ่งตัว
pub fn take_signal(set: u64) -> Option<(u32, Sender)> {
    let id = tasks::current_id();
    thread(|_| ());
    state(|s| {
        let own = s.threads.iter_mut().find(|t| t.id == id)?;
        let ready = (s.pending | own.pending) & set;
        if ready == 0 {
            return None;
        }
        let signal = ready.trailing_zeros() + 1;
        if own.pending & bit(signal) != 0 { own.pending &= !bit(signal) } else { s.pending &= !bit(signal) }
        Some((signal, s.senders[signal as usize]))
    })
}

pub fn signals_waiting(set: u64) -> bool {
    (state(|s| s.pending) | thread(|t| t.pending)) & set != 0
}

// อ่าน signalfd: struct signalfd_siginfo ตัวละ 128 ไบต์
pub fn read_signals(set: u64, out: &mut [u8], nonblocking: bool) -> i64 {
    if out.len() < 128 {
        return -EINVAL;
    }
    let mut n = 0;
    loop {
        let seen = tasks::event_count();
        while n + 128 <= out.len() {
            let Some((signal, from)) = take_signal(set) else { break };
            let mut b = [0u8; 128];
            for (at, v) in [(0, signal), (8, from.code as u32), (12, from.pid), (16, from.uid), (40, from.status as u32)] {
                b[at..at + 4].copy_from_slice(&v.to_le_bytes());
            }
            out[n..n + 128].copy_from_slice(&b);
            n += 128;
        }
        if n > 0 {
            return n as i64;
        }
        if nonblocking {
            return -EAGAIN;
        }
        if let Err(e) = wait(seen, u64::MAX) {
            return e;
        }
    }
}

// rt_sigtimedwait
fn wait_signal(set: u64, info: u64, timeout: u64) -> Result<i64, i64> {
    let set = user_slice(set, 8).and_then(|b| u64_at(&b, 0)).ok_or(-EFAULT)?;
    let end = if timeout == 0 { u64::MAX } else { ticks().saturating_add(read_time(timeout)?) };
    loop {
        let seen = tasks::event_count();
        if let Some((signal, from)) = take_signal(set) {
            if info != 0 && put(info, &from.info(signal)) < 0 {
                return Err(-EFAULT);
            }
            return Ok(signal as i64);
        }
        if ticks() >= end {
            return Err(-EAGAIN);
        }
        wait(seen, end)?;
    }
}

// ---------- โปรแกรมลูกและ pidfd ----------

pub fn ended(pid: u32) -> bool {
    !STATES.lock().iter().any(|s| s.pid == pid && s.ended.is_none()) || !tasks::alive(pid)
}

// waitid(แบบ, หมายเลข, ที่เขียนผล, ธง, การใช้ทรัพยากร)
fn wait_id(kind: u64, id: u64, info: u64, options: u64, usage: u64) -> Result<i64, i64> {
    let which = match kind {
        0 => Which::Any,
        1 => Which::Program(id as u32),
        2 => Which::Group(if id == 0 { state(|s| s.group) } else { id as u32 }),
        3 => match object(id) {
            Some(Object::Process(pid)) => Which::Program(pid),
            Some(_) => return Err(-EINVAL),
            None => return Err(-EBADF),
        },
        _ => return Err(-EINVAL),
    };
    if options & 4 == 0 {
        return Err(-EINVAL); // เราบอกได้เฉพาะลูกที่จบ (WEXITED)
    }
    let done = wait_child(which, options & 1 != 0, options & 0x100_0000 != 0)?;
    if info != 0 {
        let b = match &done {
            Some(d) => {
                let (code, status) = if d.status & 0x7F == 0 { (1, d.status >> 8 & 0xFF) } else { (2, d.status & 0x7F) };
                Sender { code, pid: d.shown, uid: tasks::cred().uid, status: status as i32 }.info(SIGCHLD)
            }
            None => [0; 128],
        };
        if put(info, &b) < 0 {
            return Err(-EFAULT);
        }
    }
    if let (Some(d), 1..) = (&done, usage) {
        put(usage, &usage_bytes(d.time));
    }
    Ok(0)
}

pub fn open_process(pid: u32, flags: u64) -> i64 {
    if !STATES.lock().iter().any(|s| s.pid == pid) {
        return -ESRCH;
    }
    add_fd(Object::Process(pid), flags & 0x800 | 0x80002, 0)
}

// ---------- ทรัพยากร ----------

// ลำดับตาม RLIMIT_*: 3 = stack, 7 = จำนวน fd
pub fn default_limits() -> [(u64, u64); 16] {
    let mut l = [(u64::MAX, u64::MAX); 16];
    l[3] = (MOST_STACK, u64::MAX);
    l[4] = (0, u64::MAX); // core dump: ไม่มี
    l[6] = (tasks::MAX_TASKS as u64, tasks::MAX_TASKS as u64);
    l[7] = (1024.max(MAX_FDS as u64), MAX_FDS as u64);
    l[13] = (0, 0); // nice
    l[14] = (0, 0); // realtime
    l
}

fn limit(pid: u64, what: u64, new: u64, old: u64) -> Result<i64, i64> {
    if what >= 16 {
        return Err(-EINVAL);
    }
    let me = tasks::current_process();
    let pid = if pid == 0 { me } else { pid as u32 };
    let value = match new {
        0 => None,
        _ => {
            let b = user_slice(new, 16).ok_or(-EFAULT)?;
            Some((u64_at(&b, 0).unwrap_or(0), u64_at(&b, 8).unwrap_or(0)))
        }
    };
    let cred = tasks::cred();
    if pid != me && !cred.is_root() && tasks::owner(pid) != Some(cred.uid) {
        return Err(-EPERM);
    }
    let before = {
        let mut all = STATES.lock();
        let s = all.iter_mut().find(|s| s.pid == pid).ok_or(-ESRCH)?;
        let before = s.limits[what as usize];
        if let Some((soft, hard)) = value {
            if soft > hard {
                return Err(-EINVAL);
            }
            if hard > before.1 && !cred.is_root() || what == 7 && hard > MAX_FDS as u64 {
                return Err(-EPERM);
            }
            s.limits[what as usize] = (soft, hard);
        }
        before
    };
    Ok(if old == 0 { 0 } else { put(old, &words(&[before.0, before.1])) })
}

// struct rusage: เราแยกเวลาในโปรแกรมกับในเคอร์เนลไม่ได้ นับเป็นของโปรแกรมทั้งหมด
pub fn usage_bytes(ns: u64) -> Vec<u8> {
    let mut b = words(&[0; 18]);
    b[..16].copy_from_slice(&words(&[ns / 1_000_000_000, ns % 1_000_000_000 / 1000]));
    let peak = tasks::current_space().map_or(0, |s| s.with(|m| m.resident as u64 * 4));
    b[32..40].copy_from_slice(&peak.to_le_bytes());
    b
}

// ---------- ชื่อและตัวเลือกของโปรแกรม (prctl) ----------

// สิทธิ์พิเศษที่มีผลอยู่ (capability): ในกรง = เฉพาะเรื่องในโลกย่อยนั้น
fn rights_now() -> u64 {
    let cage = state(|s| s.cage.clone());
    if cage.user.is_some() { cage.caps } else if tasks::cred().is_root() { u64::MAX >> 23 } else { 0 }
}

fn process_control(what: u64, a: u64, b: u64) -> i64 {
    match what {
        1 if a <= 64 => state(|s| {
            s.death_signal = a as u32;
            0
        }),
        2 => put(a, &state(|s| s.death_signal).to_le_bytes()),
        3 => 1,            // GET_DUMPABLE
        4 if a <= 1 => 0,  // SET_DUMPABLE: เราไม่เขียน core dump อยู่แล้ว
        7 => 0,            // GET_KEEPCAPS
        15 => match text_at(a) {
            Ok(name) => {
                tasks::rename(&name.chars().take(15).collect::<String>());
                0
            }
            Err(e) => e,
        },
        16 => {
            let mut out = [0u8; 16];
            let name = tasks::name();
            let n = name.len().min(15);
            out[..n].copy_from_slice(&name.as_bytes()[..n]);
            put(a, &out)
        }
        21 => if thread(|t| t.filter.is_some()) { 2 } else { 0 }, // GET_SECCOMP
        22 if a == 2 => cage::add_filter(b, false), // SET_SECCOMP แบบตัวกรอง (แบบ strict ไม่มี)
        23 if a <= 40 => tasks::cred().is_root() as i64,
        29 => 0,
        30 => 50_000,
        // NO_NEW_PRIVS: exec ของเราไม่เคยเพิ่มสิทธิ์ให้ใคร (ไม่มี setuid) สัญญานี้จึงจริงเสมอ
        38 if a == 1 && b == 0 => {
            state(|s| s.cage.no_new_rights = true);
            0
        }
        39 => state(|s| s.cage.no_new_rights) as i64,
        _ => -EINVAL,
    }
}

// ---------- ก๊อปไฟล์ในเคอร์เนล ----------

// จาก fd หนึ่งไปอีก fd โดยไม่ผ่านโปรแกรม offsets = ที่อยู่ของตัวเลขตำแหน่ง (0 = ใช้ตำแหน่งของ fd เอง)
fn copy_between(from: u64, from_at: u64, to: u64, to_at: u64, count: u64) -> Result<i64, i64> {
    let source = match object(from).ok_or(-EBADF)? {
        Object::File(f) => f,
        _ => return Err(-EINVAL),
    };
    let target = object(to).ok_or(-EBADF)?;
    if !source.lock().readable {
        return Err(-EBADF);
    }
    let place = |at: u64| if at == 0 { Ok(None) } else { user_slice(at, 8).and_then(|b| u64_at(&b, 0)).map(Some).ok_or(-EFAULT) };
    let (start, target_start) = (place(from_at)?, place(to_at)?);
    let handle = source.lock().handle.clone();
    let mut at = start.unwrap_or(source.lock().pos as u64);
    let mut done = 0u64;
    let count = count.min(0x7FFF_F000);
    let mut buffer = alloc::vec![0u8; count.min(256 << 10) as usize];
    let mut result = Ok(());
    while done < count {
        let n = buffer.len().min((count - done) as usize);
        let n = match handle.read(at as usize, &mut buffer[..n]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                result = Err(errno(e));
                break;
            }
        };
        let wrote = write_bytes(to, &target, &buffer[..n], target_start.map(|t| t + done));
        if wrote <= 0 {
            result = if wrote < 0 { Err(wrote) } else { Ok(()) };
            break;
        }
        at += wrote as u64;
        done += wrote as u64;
        if (wrote as usize) < n || tasks::should_stop() {
            break;
        }
    }
    if done == 0 {
        result?;
    }
    match start {
        Some(_) => { put(from_at, &at.to_le_bytes()); }
        None => source.lock().pos = at as usize,
    }
    if let Some(t) = target_start {
        put(to_at, &(t + done).to_le_bytes());
    }
    Ok(done as i64)
}

// fallocate: จองที่ล่วงหน้า (0), จองโดยไม่เปลี่ยนขนาด (1), เจาะรูให้เป็นศูนย์ (3)
fn allocate(fd: u64, mode: u64, start: u64, length: u64) -> i64 {
    let file = match object(fd) {
        Some(Object::File(f)) => f,
        Some(_) => return -ENODEV,
        None => return -EBADF,
    };
    let Some(end) = start.checked_add(length).filter(|&e| length > 0 && e <= fs::MAX_FILE as u64) else { return -EINVAL };
    let (handle, writable, seals) = { let f = file.lock(); (f.handle.clone(), f.writable, f.sealed().unwrap_or(0)) };
    if !writable {
        return -EBADF;
    }
    match mode {
        0 if end > handle.len() as u64 => if seals & SEAL_GROW != 0 { -EPERM } else { simple(handle.set_len(end as usize)) },
        0 | 1 => 0,
        // หน่วยความจำร่วม: เราเจาะแล้วคืนแรมให้ไม่ได้จริง (อีกโปรแกรมใช้หน้านั้นอยู่) จึงบอกว่าทำไม่ได้
        // โปรแกรมอย่าง foot จะเลิกจองพื้นที่เผื่อไว้หลายร้อย MB แล้วใช้วิธีธรรมดาแทน
        3 if file.lock().seals.is_some() => -ENOTSUP,
        3 => {
            let zeros = alloc::vec![0u8; 65536];
            let end = end.min(handle.len() as u64);
            let mut at = start;
            while at < end {
                let n = (end - at).min(65536) as usize;
                if let Err(e) = handle.write(Some(at as usize), &zeros[..n]) {
                    return errno(e);
                }
                at += n as u64;
            }
            0
        }
        _ => -ENOTSUP,
    }
}

// ---------- ผนึกของ memfd ----------
// ผู้ส่งหน่วยความจำให้อีกโปรแกรม (ผ่าน unix socket) สัญญาได้ว่า "จะไม่แก้/ไม่หดแล้ว" ผู้รับจึงใช้ได้โดยไม่กลัวเนื้อเปลี่ยนใต้มือ

pub const SEAL_SEAL: u32 = 1;
pub const SEAL_SHRINK: u32 = 2;
pub const SEAL_GROW: u32 = 4;
pub const SEAL_WRITE: u32 = 8;
pub const SEAL_FUTURE: u32 = 16;

pub fn seals(file: &SpinLock<File>, add: Option<u64>) -> i64 {
    let f = file.lock();
    let (writable, Some(cell)) = (f.writable, &f.seals) else { return -EINVAL };
    let now = cell.load(Ordering::SeqCst);
    let Some(add) = add else { return now as i64 };
    if add & !0x1F != 0 {
        return -EINVAL;
    }
    if now & SEAL_SEAL != 0 || !writable {
        return -EPERM;
    }
    // ห้ามเขียนแล้ว แต่ยังมีคน mmap แบบเขียนได้ค้างอยู่ = สัญญาไม่ได้
    if add as u32 & SEAL_WRITE != 0 && is_mapped_for_writing(&f.handle) {
        return -16; // EBUSY
    }
    cell.fetch_or(add as u32, Ordering::SeqCst);
    0
}

fn is_mapped_for_writing(handle: &Arc<fs::Handle>) -> bool {
    let me = tasks::current_space();
    me.is_some_and(|space| space.with(|m| m.regions.values().any(|r| r.shared && r.allowed & WRITE != 0 && matches!(&r.kind, Kind::File { handle: h, .. } if h.number() == handle.number()))))
}

// ---------- ไฟล์พิเศษ ----------

// mknod: ไฟล์ธรรมดา, ท่อมีชื่อ (FIFO), socket ส่วนไฟล์อุปกรณ์ไม่ให้ใครสร้าง
fn make_node(path: &str, mode: u64) -> i64 {
    let bits = mode as u16 & 0o777 & !state(|s| s.umask);
    match mode as u16 & 0xF000 {
        0 | 0x8000 => {
            if FS.lock().exists(path) {
                return -EEXIST;
            }
            let made = FS.lock().create(path);
            simple(made.and_then(|_| FS.lock().chmod(path, bits)))
        }
        kind @ (FIFO_FILE | SOCKET_FILE) => simple(FS.lock().make_special(path, kind, bits).map(|_| ())),
        _ => -EPERM,
    }
}

static FIFOS: SpinLock<Vec<(u64, alloc::sync::Weak<Pipe>)>> = SpinLock::new(Vec::new());

// เปิดท่อมีชื่อ: รอจนอีกฝั่งมาเปิดด้วย (O_NONBLOCK = ไม่รอ)
pub fn open_fifo(id: u64, flags: u64) -> i64 {
    let pipe = {
        let mut all = FIFOS.lock();
        all.retain(|(_, p)| p.strong_count() > 0);
        match all.iter().find(|(i, _)| *i == id).and_then(|(_, p)| p.upgrade()) {
            Some(p) => p,
            None => {
                let p = Arc::new(Pipe::default());
                all.push((id, Arc::downgrade(&p)));
                p
            }
        }
    };
    let (object, ours, other) = match flags & 3 {
        0 => (Object::PipeRead(pipe.clone()), 0, 1),
        1 => (Object::PipeWrite(pipe.clone()), 1, 0),
        _ => (Object::PipeBoth(pipe.clone()), 0, 0),
    };
    let held = |side: usize| if side == 0 { &pipe.readers } else { &pipe.writers };
    if flags & 3 == 1 && flags & 0x800 != 0 && pipe.readers.load(Ordering::SeqCst) == 0 {
        return -ENXIO;
    }
    let fd = Fd::new(object, flags);
    let before = pipe.opened[other].load(Ordering::SeqCst);
    pipe.opened[ours].fetch_add(1, Ordering::SeqCst);
    tasks::notify_event();
    if flags & 3 != 2 && flags & 0x800 == 0 {
        loop {
            let seen = tasks::event_count();
            sweep();
            if held(other).load(Ordering::SeqCst) > 0 || pipe.opened[other].load(Ordering::SeqCst) != before {
                break;
            }
            if let Err(e) = wait(seen, u64::MAX) {
                close_fd(fd);
                return e;
            }
        }
    }
    install(fd, 0)
}

// ---------- ตัวตน (setuid ฯลฯ) และรากแยก (chroot) ----------

// เปลี่ยนชุดผู้ใช้หรือกลุ่ม: root เป็นใครก็ได้ คนอื่นสลับได้แค่ระหว่างสามค่าที่ตัวเองมีอยู่แล้ว (-1 = ไม่เปลี่ยน)
fn change_ids(group: bool, new: [u32; 3]) -> i64 {
    let mut cred = tasks::cred();
    let result = state(|s| {
        let now = if group { s.ids.group } else { s.ids.user };
        let root = s.ids.user[1] == 0;
        if !root && new.iter().any(|n| *n != u32::MAX && !now.contains(n)) {
            return Err(-EPERM);
        }
        let mut next = now;
        for (slot, value) in next.iter_mut().zip(new).filter(|(_, v)| *v != u32::MAX) {
            *slot = value;
        }
        if group { s.ids.group = next } else { s.ids.user = next }
        Ok(next[1])
    });
    match result {
        Ok(id) => {
            if group { cred.gid = id } else { cred.uid = id }
            tasks::set_process_cred(cred);
            0
        }
        Err(e) => e,
    }
}

fn identity(number: u64, a: u64, b: u64, c: u64) -> Option<i64> {
    const SAME: u32 = u32::MAX;
    let group = matches!(number, 104 | 106 | 108 | 114 | 119 | 120 | 123);
    let ids = state(|s| if group { s.ids.group } else { s.ids.user });
    let (x, y, z) = (a as u32, b as u32, c as u32);
    Some(match number {
        102 | 104 => ids[0] as i64,
        107 | 108 => ids[1] as i64,
        118 | 120 => if [a, b, c].into_iter().zip(ids).any(|(p, id)| put(p, &id.to_le_bytes()) < 0) { -EFAULT } else { 0 },
        // setuid/setgid: root เปลี่ยนทั้งสามชุด (กลับมาเป็น root ไม่ได้อีก) คนอื่นเปลี่ยนเฉพาะที่มีผล
        105 | 106 => change_ids(group, if tasks::cred().is_root() { [x; 3] } else { [SAME, x, SAME] }),
        // setreuid: ตัวที่เก็บไว้ตามไปด้วยเมื่อเปลี่ยนตัวจริง หรือตัวที่มีผลไม่เท่าตัวจริงเดิม
        113 | 114 => {
            let saved = if x != SAME || y != SAME && y != ids[0] { if y == SAME { ids[1] } else { y } } else { SAME };
            change_ids(group, [x, y, saved])
        }
        117 | 119 => change_ids(group, [x, y, z]),
        122 | 123 => ids[1] as i64, // setfsuid: ไม่เปลี่ยน ตอบค่าปัจจุบัน (โปรแกรมเรียกซ้ำเพื่อดูว่าสำเร็จไหม)
        115 => {
            let cred = tasks::cred();
            let list = cred.groups();
            let bytes: Vec<u8> = list.iter().flat_map(|g| g.to_le_bytes()).collect();
            if a as i32 as usize >= list.len() && a != 0 {
                if put(b, &bytes) < 0 { -EFAULT } else { list.len() as i64 }
            } else if a == 0 { list.len() as i64 } else { -EINVAL }
        }
        116 => {
            let mut cred = tasks::cred();
            if !cred.is_root() {
                return Some(-EPERM);
            }
            if a > crate::users::MAX_GROUPS as u64 {
                return Some(-EINVAL);
            }
            let Some(raw) = user_slice(b, a * 4) else { return Some(-EFAULT) };
            let list: Vec<u32> = raw.chunks_exact(4).map(|g| u32_at(g, 0).unwrap_or(0)).collect();
            drop(raw);
            cred.set_groups(&list);
            tasks::set_process_cred(cred);
            0
        }
        161 => match path_at(HERE, a) {
            Ok(_) if !state(|s| s.cage.clone()).may(cage::SYS_CHROOT) => -EPERM,
            // โฟลเดอร์ใน /proc ของโปรแกรมที่กำลังจะจบ = วิธีที่ Chromium ขอ "รากที่ไม่มีอะไรเลย"
            Ok(path) if path == cage::VOID || path.starts_with("proc/") && path.ends_with("/fdinfo") && matches!(proc::node(&path), Some(Node::Folder(_))) => {
                let Some(number) = FS.lock().add_root(cage::VOID) else { return Some(-ENOMEM) };
                for pid in share(|s| s.root = Arc::from(cage::VOID)) {
                    tasks::set_root(pid, number);
                }
                0
            }
            Ok(_) if !tasks::cred().is_root() => -EPERM, // คนที่เป็นใหญ่แค่ในกรง: เข้ารากว่างได้อย่างเดียว
            Ok(path) => {
                let path = FS.lock().real(&path, true).into_owned();
                if !FS.lock().is_dir(&path) {
                    return Some(-ENOTDIR);
                }
                let Some(number) = FS.lock().add_root(&path) else { return Some(-ENOMEM) };
                for pid in share(|s| s.root = Arc::from(path.as_str())) {
                    tasks::set_root(pid, number);
                }
                0
            }
            Err(e) => e,
        },
        _ => return None,
    })
}

// ---------- ตารางเลข ----------

// None = ไม่ใช่เลขของไฟล์นี้
pub fn handle(number: u64, a: u64, b: u64, c: u64, d: u64, e: u64, f: u64) -> Option<i64> {
    let flat = |r: Result<i64, i64>| r.unwrap_or_else(|e| e);
    let _ = f;
    Some(match number {
        283 => match a {
            0 | 1 | 7 | 8 | 9 => add_fd(Object::Timer(Arc::new(SpinLock::new(Timer { clock: a, next: 0, every: 0, set: 0 }))), b & 0x80800 | 2, 0),
            _ => -EINVAL,
        },
        286 => flat(set_timer(a, b, c, d)),
        287 => match timer_of(a) {
            Ok(t) => { let now = timer_state(&t.lock()); put(b, &words(&now)) }
            Err(e) => e,
        },
        282 | 289 => {
            // signalfd: a = -1 สร้างใหม่ ไม่งั้นเปลี่ยนชุดของตัวเดิม
            let Some(set) = user_slice(b, 8).and_then(|b| u64_at(&b, 0)) else { return Some(-EFAULT) };
            let set = set & !(bit(SIGKILL) | bit(19));
            match object(a) {
                _ if a as i32 == -1 => add_fd(Object::Signals(Arc::new(core::sync::atomic::AtomicU64::new(set))), if number == 289 { d & 0x80800 } else { 0 } | 2, 0),
                Some(Object::Signals(s)) => {
                    s.store(set, Ordering::SeqCst);
                    tasks::notify_event();
                    a as i64
                }
                Some(_) => -EINVAL,
                None => -EBADF,
            }
        }
        128 => flat(wait_signal(a, b, c)),
        434 => open_process(a as u32, b),
        424 => match object(a) {
            Some(Object::Process(pid)) if ended(pid) => -ESRCH,
            Some(Object::Process(pid)) => kill(pid as i32, b as u32),
            Some(_) => -EINVAL,
            None => -EBADF,
        },
        247 => flat(wait_id(a, b, c, d, e)),
        97 => flat(limit(0, a, 0, b)),
        160 => flat(limit(0, a, b, 0)),
        302 => flat(limit(a, b, c, d)),
        98 => {
            let me = tasks::current_process();
            let ns = match a as i32 {
                0 => tasks::cpu_time(me),
                -1 => state(|s| s.children_time),
                1 => tasks::thread_time(),
                _ => return Some(-EINVAL),
            };
            put(b, &usage_bytes(ns))
        }
        100 => {
            // times: เวลาของเรา, ของเคอร์เนล, ของลูก, ของเคอร์เนลในลูก (หน่วย tick)
            let unit = 1_000_000_000 / TIMER_HZ;
            let (mine, children) = (tasks::cpu_time(tasks::current_process()) / unit, state(|s| s.children_time) / unit);
            if a != 0 && put(a, &words(&[mine, 0, children, 0])) < 0 { -EFAULT } else { ticks() as i64 }
        }
        157 => process_control(a, b, c),
        125 => {
            // capget: root มีครบ คนอื่นไม่มีเลย
            let Some(version) = user_slice(a, 4).and_then(|b| u32_at(&b, 0)) else { return Some(-EFAULT) };
            if !matches!(version, 0x1998_0330 | 0x2007_1026 | 0x2008_0522) {
                put(a, &0x2008_0522u32.to_le_bytes());
                return Some(if b == 0 { 0 } else { -EINVAL });
            }
            let all = rights_now();
            let (low, high) = (all as u32, (all >> 32) as u32);
            let out: Vec<u8> = [low, low, 0, high, high, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
            if b == 0 { 0 } else { put(b, &out[..if version == 0x1998_0330 { 12 } else { 24 }]) }
        }
        126 => {
            // capset: นอกกรงมีแค่สองแบบ (root ครบ คนอื่นไม่มี) ขอให้เป็นอย่างที่เป็นอยู่แล้ว = ได้ อย่างอื่นทำไม่ได้
            // ในกรงทิ้งสิทธิ์ที่มีได้ทีละอย่าง (Chromium ทิ้งทั้งหมดก่อนแตะหน้าเว็บ) เพิ่มไม่ได้
            let Some(version) = user_slice(a, 4).and_then(|b| u32_at(&b, 0)) else { return Some(-EFAULT) };
            let words = if version == 0x1998_0330 { 3usize } else { 6 };
            let Some(want) = user_slice(b, words as u64 * 4) else { return Some(-EFAULT) };
            let now = rights_now();
            if state(|s| s.cage.user.is_some()) {
                let set = |k: usize| (0..words / 3).map(|i| (u32_at(&want, (i * 3 + k) * 4).unwrap_or(u32::MAX) as u64) << (32 * i)).fold(0, |a, b| a | b);
                let (using, allowed) = (set(0), set(1));
                if using & !allowed != 0 || allowed & !now != 0 {
                    return Some(-EPERM);
                }
                state(|s| s.cage.caps = using);
                return Some(0);
            }
            // ชุดละสามคำ: ใช้อยู่, ใช้ได้, ส่งต่อได้ | ชุดแรก = 32 บิตล่าง
            let same = (0..words / 3).all(|i| {
                let part = (now >> (32 * i)) as u32;
                let at = |k: usize| u32_at(&want, (i * 3 + k) * 4).unwrap_or(1);
                at(0) == part && at(1) == part && at(2) & !part == 0
            });
            if same { 0 } else { -EPERM }
        }
        135 => if a as u32 == u32::MAX || a == 0 { 0 } else { -EINVAL }, // personality: มีแบบเดียว
        // ตัวจัดเวลา: มีแบบธรรมดา (SCHED_OTHER) แบบเดียว
        142 | 251 => 0,
        143 => put(b, &0u32.to_le_bytes()),
        144 => match b { 0 | 3 | 5 => 0, 1 | 2 => -EPERM, _ => -EINVAL },
        145 | 252 => 0,
        146 | 147 => match a { 1 | 2 => if number == 146 { 99 } else { 1 }, 0 | 3 | 5 => 0, _ => -EINVAL },
        148 => put(b, &words(&[0, 1_000_000_000 / TIMER_HZ])),
        309 => {
            let cpu = tasks::current_core() as u32;
            if a != 0 && put(a, &cpu.to_le_bytes()) < 0 || b != 0 && put(b, &0u32.to_le_bytes()) < 0 { -EFAULT } else { 0 }
        }
        40 => flat(copy_between(b, c, a, 0, d)),
        326 => match object(c) {
            Some(Object::File(_)) if f == 0 => flat(copy_between(a, b, c, d, e)),
            Some(_) => -EINVAL,
            None => -EBADF,
        },
        275 | 276 | 278 => -EINVAL, // splice, tee, vmsplice: โปรแกรมมีทางธรรมดาสำรองเสมอ
        285 => allocate(a, b, c, d),
        436 => {
            // close_range(แรก, สุดท้าย, ธง) ธง 4 = แค่ให้ปิดตอน exec
            if a > b {
                return Some(-EINVAL);
            }
            let (first, last) = (a as usize, b.min(MAX_FDS as u64) as usize);
            let closed: Vec<(u64, Option<Fd>)> = state(|s| {
                let slots = s.fds.iter_mut().enumerate().skip(first).take_while(|(i, _)| *i <= last);
                if c & 4 != 0 {
                    slots.for_each(|(_, f)| if let Some(f) = f { f.cloexec = true });
                    Vec::new()
                } else {
                    slots.filter(|(_, f)| f.is_some()).map(|(i, f)| (i as u64, f.take())).collect()
                }
            });
            for (number, fd) in closed {
                socket::forget_fd(number);
                if let Some(fd) = fd {
                    unlock_closed(&fd.object.0);
                    close_fd(fd);
                }
            }
            0
        }
        102 | 104..=108 | 113..=120 | 122 | 123 | 161 => return identity(number, a, b, c),
        133 => path_at(HERE, a).map_or_else(|e| e, |p| make_node(&p, b)),
        259 => path_at(a, b).map_or_else(|e| e, |p| make_node(&p, c)),
        // ห้องแยก (namespace), mount, โมดูล ฯลฯ: ไม่มี และต้องไม่แกล้งว่ามี
        272 => cage::unshare(a),
        317 => cage::seccomp(a, b, c),
        165 | 166 | 308 | 155 | 169 | 175 | 176 | 313 | 246 | 167 | 168 | 170 | 171 | 164 | 227 | 305 | 159 => -EPERM,
        303 | 304 => -ENOTSUP,
        // โปรแกรมลองถามก่อนใช้ และมีทางสำรองเมื่อไม่มี: ไม่ต้องจดลง serial
        297 => kill_thread(b as u32, c as u32), // rt_tgsigqueueinfo
        329..=331 => -ENOSYS, // กุญแจหน่วยความจำ (pkey): CPU มีแต่เรายังไม่เปิด
        435 | 437 | 253 | 254 | 255 | 294 | 314 | 315 | 334 | 203 | 425..=427 | 428..=433 | 442..=446 | 449..=462 | 298 | 321 | 323 | 300 | 301 | 248..=250 | 101 | 310 | 311 | 312 => -ENOSYS,
        _ => return None,
    })
}

// ใช้ใน socket.rs: รอ fd ที่ไม่มีใครปลุก (นาฬิกา) ต้องรู้ว่าจะตื่นเองเมื่อไร
pub fn wake_at(object: &Object) -> u64 {
    match object {
        Object::Timer(t) => t.lock().wake_at(),
        _ => u64::MAX,
    }
}

