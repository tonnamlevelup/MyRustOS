// linux_proc.rs — ไฟล์ที่ไม่มีอยู่จริงบนดิสก์: /proc /dev /sys (ส่วนหนึ่งของ linux.rs)
//
// แนวคิด OS:
// - Unix ไม่มี system call ไว้ถาม "มีโปรแกรมอะไรทำงานอยู่บ้าง" แต่ทำเป็นโฟลเดอร์: /proc/123/ คือโปรแกรมหมายเลข 123
//   คำสั่ง ps ก็แค่อ่านไฟล์พวกนี้ เนื้อถูกแต่งขึ้นตอนมีคนเปิด ไม่กินที่บนดิสก์
// - /proc/self = โปรแกรมที่กำลังถาม, /proc/self/fd/3 = ของที่ fd 3 ชี้อยู่ เปิดซ้ำได้เหมือนเป็นไฟล์
// - ของคนอื่นดูได้แค่ที่ ps ใช้ เรื่องส่วนตัว (fd, ไฟล์ที่ map, โฟลเดอร์ที่อยู่) เฉพาะเจ้าของกับ root

use super::*;

pub enum Node {
    Text(String),
    Thing(Object),                // ไฟล์อุปกรณ์
    Folder(Vec<(String, u8)>),    // ชื่อ, ชนิดแบบ getdents (4 โฟลเดอร์, 8 ไฟล์, 10 ทางลัด, 2 อุปกรณ์)
    Link(String, Option<String>), // ทางลัด: ข้อความที่โปรแกรมเห็น, ที่อยู่จริงแบบภายใน (None = ไม่มีที่ให้ไป)
    Opened(Object),               // /proc/PID/fd/N
}

pub const FOLDER: u8 = 4;
const FILE: u8 = 8;
const LINK: u8 = 10;
const DEVICE: u8 = 2;

fn names(list: &[&str], kind: u8) -> Vec<(String, u8)> {
    list.iter().map(|n| (String::from(*n), kind)).collect()
}

fn link(text: &str) -> Node {
    Node::Link(String::from(text), Some(String::from(text.trim_start_matches('/'))))
}

// path แบบภายใน (ไม่มี / นำหน้า) None = ไม่ใช่ของที่นี่
pub fn node(path: &str) -> Option<Node> {
    // ไฟล์ทั่วไปมาทางนี้ทุกครั้งที่ถูก stat/open: ต้องออกให้เร็วที่สุด
    let (top, rest) = path.split_once('/').unwrap_or((path, ""));
    match top {
        "proc" => process_files(rest),
        "dev" => device(rest),
        "sys" => hardware(rest),
        "etc" => settings(rest).map(Node::Text),
        _ => None,
    }
}

fn device(name: &str) -> Option<Node> {
    Some(match name {
        "" => {
            let mut all = names(&["full", "null", "random", "tty", "urandom", "zero"], DEVICE);
            all.extend(TERMINALS.lock().iter().map(|t| (format!("tty{}", t.number), DEVICE)));
            all.extend(names(&["fd", "stderr", "stdin", "stdout"], LINK));
            all.push((String::from("ptmx"), DEVICE));
            all.extend(names(&["pts", "shm"], FOLDER));
            if crate::audio::ready() {
                all.push((String::from("snd"), FOLDER));
            }
            Node::Folder(all)
        }
        "ptmx" | "pts/ptmx" => Node::Thing(Object::Terminal(0)), // แต่ละครั้งที่เปิดได้เทอร์มินัลเสมือนอันใหม่ (ดู open)
        "pts" => Node::Folder(pty::numbers().iter().map(|n| (format!("{}", n), DEVICE)).collect()),
        _ if name.starts_with("pts/") => Node::Thing(Object::Pty(pty::find(name[4..].parse().ok()?)?, false)),
        // การ์ดเสียงแบบ ALSA ใช้พร้อมกันกี่โปรแกรมก็ได้ (ตัวผสมเสียงรวมให้) แต่ละครั้งที่เปิดได้สายใหม่ (ดู open)
        "snd" if crate::audio::ready() => Node::Folder(names(&["controlC0", "pcmC0D0p"], DEVICE)),
        "snd/controlC0" if crate::audio::ready() => Node::Thing(Object::SoundCard),
        "snd/pcmC0D0p" if crate::audio::ready() => Node::Thing(Object::Sound(sound::Pcm::open())),
        "null" => Node::Thing(Object::Null),
        "zero" => Node::Thing(Object::Zero),
        "full" => Node::Thing(Object::Full),
        "random" | "urandom" => Node::Thing(Object::Random),
        // เทอร์มินัลประจำของโปรแกรมที่ถาม: หน้าต่างของเรา หรือเทอร์มินัลเสมือน (อยู่ใน tmux)
        "tty" => Node::Thing(state(|s| s.pty.clone().map(|p| Object::Pty(p, false)).unwrap_or(Object::Terminal(if s.session == s.terminal { s.terminal } else { 0 })))),
        _ if name.starts_with("tty") => {
            let number: u32 = name[3..].parse().ok()?;
            let id = TERMINALS.lock().iter().find(|t| t.number == number)?.id;
            let cred = tasks::cred();
            (cred.is_root() || tasks::owner(id) == Some(cred.uid)).then(|| Node::Thing(Object::Terminal(id)))?
        }
        "fd" => link("/proc/self/fd"),
        "stdin" => link("/proc/self/fd/0"),
        "stdout" => link("/proc/self/fd/1"),
        "stderr" => link("/proc/self/fd/2"),
        _ => return None,
    })
}

// การตั้งค่าเน็ตที่ไลบรารี C อ่านเอง (มีไฟล์จริงบนดิสก์ = ใช้ไฟล์นั้น)
fn settings(name: &str) -> Option<String> {
    let real = || FS.lock().exists(&format!("etc/{}", name));
    Some(match name {
        "resolv.conf" if !real() => {
            let ip = crate::net::dns_server()?;
            // fe80::... ใช้ได้เฉพาะเมื่อบอกว่าการ์ดไหน
            let text = format!("nameserver {}", ip);
            text.clone() + if text.contains(" fe80:") { "%eth0\n" } else { "\n" }
        }
        "hosts" if !real() => String::from("127.0.0.1\tlocalhost myos\n::1\tlocalhost\n"),
        _ => return None,
    })
}

// /sys: แค่ส่วนที่โปรแกรมใช้ถามว่ามีกี่คอร์
fn hardware(name: &str) -> Option<Node> {
    const CPU: &str = "devices/system/cpu";
    let all = || format!("0-{}\n", tasks::cores() - 1);
    if let Some(rest) = name.strip_prefix(CPU) {
        return Some(match rest.trim_start_matches('/') {
            "" => {
                let mut list = names(&["online", "possible", "present"], FILE);
                list.extend((0..tasks::cores()).map(|i| (format!("cpu{}", i), FOLDER)));
                Node::Folder(list)
            }
            "online" | "possible" | "present" => Node::Text(if tasks::cores() == 1 { String::from("0\n") } else { all() }),
            cpu => {
                let n: usize = cpu.strip_prefix("cpu")?.parse().ok()?;
                (n < tasks::cores()).then(|| Node::Folder(Vec::new()))?
            }
        });
    }
    let folder = |list: &[&str]| Some(Node::Folder(names(list, FOLDER)));
    match name {
        "" => folder(&["devices", "kernel"]),
        "devices" => folder(&["system"]),
        "devices/system" => folder(&["cpu"]),
        "kernel" => folder(&["mm"]),
        "kernel/mm" => folder(&["transparent_hugepage"]),
        "kernel/mm/transparent_hugepage" => Some(Node::Folder(names(&["enabled"], FILE))),
        "kernel/mm/transparent_hugepage/enabled" => Some(Node::Text(String::from("always madvise [never]\n"))),
        _ => None,
    }
}

fn process_files(path: &str) -> Option<Node> {
    let me = tasks::current_process();
    let (first, rest) = path.split_once('/').unwrap_or((path, ""));
    match first {
        "" => {
            let mut list = names(&["cmdline", "cpuinfo", "filesystems", "loadavg", "meminfo", "stat", "swaps", "uptime", "version"], FILE);
            list.extend(names(&["mounts", "self", "thread-self"], LINK));
            list.push((String::from("sys"), FOLDER));
            list.extend(tasks::list().iter().filter(|t| t.id != 0).map(|t| (format!("{}", t.id), FOLDER)));
            return Some(Node::Folder(list));
        }
        // ทางลัดในนี้เป็นแบบสัมพัทธ์ (เหมือน Linux): readlink /proc/self ได้แค่หมายเลข
        "self" if rest.is_empty() => return Some(Node::Link(format!("{}", me), Some(format!("proc/{}", me)))),
        "self" => return of_process(me, rest),
        "thread-self" if rest.is_empty() => {
            let to = format!("{}/task/{}", me, tasks::current_id());
            return Some(Node::Link(to.clone(), Some(format!("proc/{}", to))));
        }
        "thread-self" => return of_process(me, rest),
        "mounts" => return Some(Node::Link(String::from("self/mounts"), Some(String::from("proc/self/mounts")))),
        "sys" => return system(rest),
        _ => {}
    }
    if let Ok(pid) = first.parse::<u32>() {
        return of_process(pid, rest);
    }
    let memory = crate::heap::stats();
    Some(Node::Text(match path {
        "meminfo" => {
            let (free, cached) = (crate::heap::free_bytes(), FS.lock().cached_bytes());
            let (used, total) = crate::swap::usage();
            let kb = |name: &str, n: usize| format!("{:<15} {:>9} kB\n", name, n / 1024);
            [kb("MemTotal:", memory.size), kb("MemFree:", free), kb("MemAvailable:", free + cached), kb("Buffers:", 0), kb("Cached:", cached), kb("SwapCached:", 0), kb("SwapTotal:", total * 4096), kb("SwapFree:", (total - used) * 4096), kb("Shmem:", 0), kb("Slab:", 0), kb("SReclaimable:", 0)].concat()
        }
        "swaps" => {
            let (used, total) = crate::swap::usage();
            format!("Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n{}", if total > 0 { format!("/swapfile                               file\t\t{}\t\t{}\t\t-2\n", total * 4, used * 4) } else { String::new() })
        }
        "uptime" => {
            let idle: u64 = tasks::list().iter().filter(|t| t.name.as_str() == "idle").map(|t| t.cpu_seconds).sum();
            format!("{}.{:02} {}.00\n", ticks() / TIMER_HZ, ticks() % TIMER_HZ, idle)
        }
        "version" => String::from("Linux version 5.15.0 (My Rust OS, Linux programs layer)\n"),
        "cmdline" => String::from("BOOT_IMAGE=/boot/kernel.bin\n"),
        "filesystems" => String::from("nodev\tproc\nnodev\ttmpfs\nnodev\tdevpts\n\text4\n\tvfat\n\texfat\n"),
        "cpuinfo" => (0..tasks::cores()).map(|i| cpu_text(i)).collect(),
        "stat" => {
            let list = tasks::list();
            let idle = list.iter().filter(|t| t.name.as_str() == "idle").map(|t| t.cpu_seconds).sum::<u64>() * TIMER_HZ;
            let busy = (ticks() * tasks::cores() as u64).saturating_sub(idle);
            let mut out = format!("cpu  {} 0 0 {} 0 0 0 0 0 0\n", busy, idle);
            let n = tasks::cores() as u64;
            (0..n).for_each(|i| out.push_str(&format!("cpu{} {} 0 0 {} 0 0 0 0 0 0\n", i, busy / n, idle / n)));
            let boot = clock(0).map_or(0, |t| t.0).saturating_sub(ticks() / TIMER_HZ);
            out.push_str(&format!("ctxt {}\nbtime {}\nprocesses {}\nprocs_running 1\nprocs_blocked 0\n", tasks::switches(), boot, list.len()));
            out
        }
        "loadavg" => {
            let ready = tasks::list().iter().filter(|t| t.state == tasks::State::Ready && t.name.as_str() != "idle").count();
            format!("{0}.00 {0}.00 {0}.00 {0}/{1} {2}\n", ready.saturating_sub(1), tasks::list().len(), me)
        }
        _ => return None,
    }))
}

fn cpu_text(i: usize) -> String {
    let brand = crate::avx::brand();
    let (avx, avx2) = (crate::avx::avx(), crate::avx::avx2());
    let mut flags = String::from("fpu tsc cx8 cmov mmx fxsr sse sse2 syscall nx lm constant_tsc");
    for (name, on) in crate::avx::features() {
        if on {
            flags.push(' ');
            flags.push_str(name);
        }
    }
    flags.push_str(if avx2 { " avx avx2" } else if avx { " avx" } else { "" });
    format!("processor\t: {0}\nvendor_id\t: {1}\nmodel name\t: {2}\nphysical id\t: 0\nsiblings\t: {3}\ncore id\t\t: {0}\ncpu cores\t: {3}\nflags\t\t: {4}\naddress sizes\t: 39 bits physical, 48 bits virtual\n\n", i, crate::avx::vendor(), brand, tasks::cores(), flags)
}

fn system(path: &str) -> Option<Node> {
    let folder = |list: &[&str], kind| Some(Node::Folder(names(list, kind)));
    Some(Node::Text(match path {
        "" => return folder(&["fs", "kernel", "vm"], FOLDER),
        "kernel" => return folder(&["cap_last_cap", "hostname", "ngroups_max", "osrelease", "ostype", "overflowgid", "overflowuid", "pid_max", "threads-max"], FILE),
        "vm" => return folder(&["max_map_count", "mmap_min_addr", "overcommit_memory", "swappiness"], FILE),
        "fs" => return folder(&["file-max", "nr_open", "pipe-max-size"], FILE),
        "kernel/hostname" => String::from("myos\n"),
        "kernel/ostype" => String::from("Linux\n"),
        "kernel/osrelease" => String::from("5.15.0-myrustos\n"),
        "kernel/overflowuid" | "kernel/overflowgid" => String::from("65534\n"),
        "kernel/cap_last_cap" => String::from("40\n"),
        "kernel/ngroups_max" => format!("{}\n", crate::users::MAX_GROUPS),
        "kernel/pid_max" => String::from("4194304\n"),
        "kernel/threads-max" => format!("{}\n", tasks::MAX_TASKS),
        "kernel/random/uuid" => {
            let mut b = [0u8; 16];
            crate::random::fill(&mut b);
            (b[6], b[8]) = (b[6] & 0x0F | 0x40, b[8] & 0x3F | 0x80);
            uuid(&b)
        }
        "kernel/random/boot_id" => {
            static BOOT: SpinLock<[u8; 16]> = SpinLock::new([0; 16]);
            let mut b = BOOT.lock();
            if *b == [0; 16] {
                crate::random::fill(&mut *b);
            }
            uuid(&b)
        }
        "vm/overcommit_memory" => String::from("0\n"),
        "vm/max_map_count" => String::from("65530\n"),
        "vm/mmap_min_addr" => format!("{}\n", crate::vm::LOW_START), // ต่ำกว่านี้ไม่มีโปรแกรมไหนขอได้จริง
        "vm/swappiness" => String::from("60\n"),
        "fs/file-max" => String::from("1000000\n"),
        "fs/nr_open" => format!("{}\n", MAX_FDS),
        "fs/pipe-max-size" => format!("{}\n", PIPE_ROOM),
        _ => return None,
    }))
}

fn uuid(b: &[u8; 16]) -> String {
    let hex: String = b.iter().map(|x| format!("{:02x}", x)).collect();
    format!("{}-{}-{}-{}-{}\n", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..])
}

// ---------- /proc/PID ----------

// แผนที่ผู้ใช้ของตัวเอง (0 = uid_map, 1 = gid_map, 2 = setgroups) ของคนอื่นเขียนไม่ได้
pub fn own_map(path: &str) -> Option<u8> {
    let (pid, what) = path.strip_prefix("proc/")?.split_once('/')?;
    if !matches!(pid, "self" | "thread-self") && pid.parse() != Ok(tasks::current_process()) {
        return None;
    }
    ["uid_map", "gid_map", "setgroups"].iter().position(|n| *n == what).map(|i| i as u8)
}

// เจ้าของของที่แต่งขึ้น: /proc/PID เป็นของคนที่รันโปรแกรมนั้น (ps, htop ดูจากตรงนี้) นอกนั้นของ root
pub fn owner_of(path: &str) -> (u32, u32) {
    let first = path.strip_prefix("proc/").and_then(|p| p.split('/').next()).unwrap_or("");
    let pid = if matches!(first, "self" | "thread-self") { Some(tasks::current_process()) } else { first.parse().ok() };
    let Some(pid) = pid else { return (0, 0) };
    STATES.lock().iter().find(|s| s.pid == pid).map(|s| (s.ids.user[1], s.ids.group[1])).unwrap_or_else(|| (tasks::owner(pid).unwrap_or(0), 0))
}

struct About {
    parent: u32,
    group: u32,
    session: u32,
    tty: u64, // เทอร์มินัลประจำ (เลขอุปกรณ์)
    line: Arc<[u8]>,
    exe: String,
    cwd: String,
    root: Arc<str>,
    cage: cage::Cage,
    filtered: bool,
    ids: Ids,
    blocked: u64,
    pending: u64,
    ended: bool,
    threads: Vec<u32>,
}

fn about(pid: u32) -> Option<About> {
    let numbers: Vec<(u32, u32)> = TERMINALS.lock().iter().map(|t| (t.id, t.number)).collect();
    STATES.lock().iter().find(|s| s.pid == pid).map(|s| About {
        tty: match &s.pty {
            Some(p) => p.about().1,
            None => numbers.iter().find(|n| n.0 == s.terminal && s.session == s.terminal).map_or(0, |n| 0x400 | n.1 as u64),
        },
        parent: s.parent,
        group: s.group,
        session: s.session,
        line: s.line.clone(),
        exe: s.exe.clone(),
        cwd: s.cwd.clone(),
        root: s.root.clone(),
        cage: s.cage.clone(),
        filtered: s.threads.first().is_some_and(|t| t.filter.is_some()),
        ids: s.ids,
        blocked: s.threads.first().map_or(0, |t| t.blocked),
        pending: s.pending,
        ended: s.ended.is_some(),
        threads: s.threads.iter().map(|t| t.id).collect(),
    })
}

fn of_process(pid: u32, path: &str) -> Option<Node> {
    let me = tasks::current_process();
    if pid == 0 {
        return None; // Linux ไม่มีหมายเลขนี้
    }
    let mut task = if pid == me && !matches!(path, "stat" | "status" | "statm") { None } else { Some(tasks::list().into_iter().find(|t| t.id == pid)?) };
    // หมายเลข 1 ของ Linux = โปรแกรมแรกที่เป็นแม่ของทุกตัว ของเราคือตัว OS เอง (ในตารางงานเป็น "idle" ซึ่งใช้ CPU ที่เหลือทั้งหมด)
    if let Some(t) = task.as_mut().filter(|t| t.id == 1) {
        t.name = crate::strbuf::StrBuf::new();
        t.name.push_str("myos");
        t.cpu_seconds = 0;
    }
    let about = about(pid);
    let cred = tasks::cred();
    let mine = pid == me || cred.is_root() || task.as_ref().is_some_and(|t| t.uid == cred.uid);
    let viewer = state(|s| s.root.clone());
    let place = |path: &str| Node::Link(format!("/{}", seen(&viewer, path)), Some(String::from(path)));
    let (first, rest) = path.split_once('/').unwrap_or((path, ""));
    match first {
        "" => {
            let mut list = names(&["cgroup", "cmdline", "comm", "environ", "gid_map", "limits", "loginuid", "maps", "mountinfo", "mounts", "oom_score", "oom_score_adj", "setgroups", "stat", "statm", "status", "uid_map"], FILE);
            list.push((String::from("task"), FOLDER));
            if mine {
                list.extend(names(&["cwd", "exe", "root"], LINK));
                list.extend(names(&["fd", "fdinfo", "ns"], FOLDER));
            }
            return Some(Node::Folder(list));
        }
        "fd" | "fdinfo" if mine => {
            if rest.is_empty() {
                let open: Vec<usize> = STATES.lock().iter().find(|s| s.pid == pid)?.fds.iter().enumerate().filter(|(_, f)| f.is_some()).map(|(i, _)| i).collect();
                return Some(Node::Folder(open.into_iter().map(|i| (format!("{}", i), if first == "fd" { LINK } else { FILE })).collect()));
            }
            let (number, inner) = rest.split_once('/').unwrap_or((rest, ""));
            let number: usize = number.parse().ok()?;
            let fd = STATES.lock().iter().find(|s| s.pid == pid)?.fds.get(number)?.clone()?;
            if first == "fdinfo" {
                let at = if let Object::File(f) = &fd.object.0 { f.lock().pos } else { 0 };
                return Some(Node::Text(format!("pos:\t{}\nflags:\t0{:o}\nmnt_id:\t1\n", at, fd.flags.load(Ordering::Relaxed))));
            }
            return match (&fd.object.0, inner) {
                (o, "") => Some(Node::Opened(o.clone())),
                _ => None,
            };
        }
        "task" => {
            let threads = about.map_or(alloc::vec![pid], |a| a.threads);
            if rest.is_empty() {
                return Some(Node::Folder(threads.iter().map(|t| (format!("{}", t), FOLDER)).collect()));
            }
            let (thread, inner) = rest.split_once('/').unwrap_or((rest, ""));
            let thread: u32 = thread.parse().ok()?;
            if !threads.contains(&thread) || inner.starts_with("task") {
                return None;
            }
            // ของ thread เอง: ชื่อ สถานะ เวลา CPU (top -H, ps -L) ที่เหลือเหมือนกันทั้งโปรแกรม
            if let ("stat" | "comm", Some((name, state, time))) = (inner, tasks::thread_info(thread)) {
                if inner == "comm" {
                    return Some(Node::Text(format!("{}\n", name.as_str())));
                }
                let Some(Node::Text(whole)) = of_process(pid, "stat") else { return None };
                let mut fields: Vec<&str> = whole.rsplit_once(") ")?.1.split(' ').collect();
                let time = format!("{}", time / (1_000_000_000 / TIMER_HZ));
                fields[0] = match state { tasks::State::Ready => "R", tasks::State::Done(_) => "Z", _ => "S" };
                fields[11] = &time;
                return Some(Node::Text(format!("{} ({}) {}", thread, name.as_str(), fields.join(" "))));
            }
            return of_process(pid, inner);
        }
        "ns" if mine => {
            const SPACES: [&str; 4] = ["net", "pid", "pid_for_children", "user"];
            if rest.is_empty() {
                return Some(Node::Folder(names(&SPACES, LINK)));
            }
            // ปลายทางของทางลัดนี้ไม่ใช่ไฟล์จริง: มีไว้ให้ "มีอยู่" เวลาโปรแกรมเช็ก
            if let Some(what) = rest.strip_suffix(".space") {
                return SPACES.contains(&what).then(|| Node::Text(String::new()));
            }
            return cage::space_link(&about?.cage, rest).map(|t| Node::Link(t, Some(format!("proc/{}/ns/{}.space", pid, rest))));
        }
        "exe" if mine && rest.is_empty() => return Some(place(&about?.exe)),
        "cwd" if mine && rest.is_empty() => return Some(place(&about?.cwd)),
        "root" if mine && rest.is_empty() => return Some(place(&about?.root)),
        _ => {}
    }
    Some(Node::Text(match path {
        "maps" | "smaps" if pid == me => {
            let text = tasks::current_space()?.with(|m| m.describe());
            if viewer.is_empty() { text } else { text.replace(&format!(" /{}/", viewer), " /") }
        }
        "maps" | "smaps" | "environ" => String::new(),
        "statm" => {
            let (size, here) = sizes(pid, task.as_ref()?.memory);
            format!("{} {} 0 0 0 {} 0\n", size, here, size)
        }
        "comm" => match &task {
            Some(t) => format!("{}\n", t.name.as_str()),
            None => format!("{}\n", tasks::name()),
        },
        "cmdline" => about.map_or(String::new(), |a| String::from_utf8_lossy(&a.line).into_owned()),
        "stat" => {
            let t = task?;
            let (size, here) = sizes(pid, t.memory);
            let (parent, group, session, ended) = about.as_ref().map_or((0, 0, 0, false), |a| (a.parent, a.group, a.session, a.ended));
            let time = tasks::cpu_time(pid) / (1_000_000_000 / TIMER_HZ);
            let time = if about.is_some() { time } else { t.cpu_seconds * TIMER_HZ };
            let started = (ticks() / TIMER_HZ).saturating_sub(t.age_seconds) * TIMER_HZ;
            let name: String = t.name.as_str().chars().take(15).collect();
            let flags = if about.is_some() || t.user { 0 } else { 0x20_0000 }; // งานของเคอร์เนล
            format!("{} ({}) {} {} {} {} {} {} {} 0 0 0 0 {} 0 0 0 {} {} {} 0 {} {} {} 18446744073709551615 0 0 0 0 0 {} {} 0 0 0 0 0 17 0 0 0 0 0 0 0 0 0 0 0 0 0 0\n",
                pid, name, letter(&t, ended), parent, group, session, about.as_ref().map_or(0, |a| a.tty), group, flags, time, 20 + t.nice as i32, t.nice, t.threads, started, size * PAGE, here,
                about.as_ref().map_or(0, |a| a.pending), about.as_ref().map_or(0, |a| a.blocked))
        }
        "status" => {
            let t = task?;
            let (size, here) = sizes(pid, t.memory);
            let (parent, ids, ended) = about.as_ref().map_or((0, Ids::of(t.uid, t.uid), false), |a| (a.parent, a.ids, a.ended));
            let state_name = match letter(&t, ended) { 'R' => "R (running)", 'Z' => "Z (zombie)", _ => "S (sleeping)" };
            let mut out = format!("Name:\t{}\nUmask:\t0022\nState:\t{}\nTgid:\t{}\nNgid:\t0\nPid:\t{}\nPPid:\t{}\nTracerPid:\t0\n", t.name.as_str(), state_name, pid, pid, parent);
            out.push_str(&format!("Uid:\t{0}\t{1}\t{2}\t{1}\nGid:\t{3}\t{4}\t{5}\t{4}\nFDSize:\t64\nGroups:\t{6}\n", ids.user[0], ids.user[1], ids.user[2], ids.group[0], ids.group[1], ids.group[2],
                if pid == me { cred.groups().iter().map(|g| format!("{} ", g)).collect::<String>() } else { String::new() }));
            let swap = if pid == me { tasks::current_space().map_or(0, |s| s.with(|m| m.swapped)) } else { 0 };
            out.push_str(&format!("VmPeak:\t{0:>8} kB\nVmSize:\t{0:>8} kB\nVmHWM:\t{1:>8} kB\nVmRSS:\t{1:>8} kB\nVmSwap:\t{2:>8} kB\nThreads:\t{3}\n", size * 4, here * 4, swap * 4, t.threads));
            let caps = match &about {
                Some(a) if a.cage.user.is_some() => a.cage.caps,
                _ => if ids.user[1] == 0 { u64::MAX >> 23 } else { 0 },
            };
            out.push_str(&format!("SigPnd:\t{0:016x}\nShdPnd:\t{0:016x}\nSigBlk:\t{1:016x}\nCapInh:\t{2:016x}\nCapPrm:\t{3:016x}\nCapEff:\t{3:016x}\nCapBnd:\t{3:016x}\nCapAmb:\t{2:016x}\nNoNewPrivs:\t{5}\nSeccomp:\t{6}\nCpus_allowed_list:\t0-{4}\n",
                about.as_ref().map_or(0, |a| a.pending), about.as_ref().map_or(0, |a| a.blocked), 0, caps, tasks::cores() - 1,
                about.as_ref().is_some_and(|a| a.cage.no_new_rights) as u32, if about.as_ref().is_some_and(|a| a.filtered) { 2 } else { 0 }));
            out
        }
        "mounts" => mounts().iter().map(|m| format!("{} {} {} rw,relatime 0 0\n", m.0, m.1, m.2)).collect(),
        "mountinfo" => mounts().iter().enumerate().map(|(i, m)| format!("{} {} 0:{} / {} rw,relatime - {} {} rw\n", i + 1, (i > 0) as u32, i + 1, m.1, m.2, m.0)).collect(),
        "limits" => String::from("Limit                     Soft Limit           Hard Limit           Units     \n"),
        "cgroup" => String::from("0::/\n"),
        "uid_map" | "gid_map" | "setgroups" => {
            let a = about?;
            cage::map_text(&a.cage, path, a.ids.user[1], a.ids.group[1])
        }
        "oom_score" | "oom_score_adj" => String::from("0\n"),
        "loginuid" => format!("{}\n", u32::MAX),
        _ => return None,
    }))
}

fn mounts() -> [(&'static str, &'static str, &'static str); 5] {
    [("/dev/root", "/", "ext4"), ("proc", "/proc", "proc"), ("sysfs", "/sys", "sysfs"), ("devtmpfs", "/dev", "devtmpfs"), ("tmpfs", "/dev/shm", "tmpfs")]
}

// (ที่ขอไว้, ที่อยู่ใน RAM) เป็นหน้า
fn sizes(pid: u32, memory: usize) -> (u64, u64) {
    if pid == tasks::current_process() {
        if let Some(space) = tasks::current_space() {
            return space.with(|m| (m.regions.iter().map(|(s, r)| r.end - s).sum::<u64>() / PAGE, m.resident as u64));
        }
    }
    let pages = memory as u64 / PAGE;
    (pages, pages)
}

fn letter(t: &tasks::TaskInfo, ended: bool) -> char {
    match t.state {
        _ if ended => 'Z',
        _ if t.id == 1 => 'S',
        tasks::State::Ready => 'R',
        tasks::State::Done(_) => 'Z',
        _ => 'S',
    }
}

// ของที่ fd ชี้อยู่ เป็นข้อความแบบที่ readlink /proc/self/fd/N ตอบ
pub fn describe(object: &Object) -> String {
    let root = state(|s| s.root.clone());
    let at = |p: *const u8| p as u64 >> 4;
    match object {
        Object::File(f) => {
            let f = f.lock();
            match (f.path.as_str(), &f.seals) {
                (_, Some(_)) => String::from("/memfd: (deleted)"),
                ("", _) => String::from("/deleted (deleted)"),
                (path, _) => format!("/{}", seen(&root, path)),
            }
        }
        Object::Folder { path, .. } => format!("/{}", seen(&root, path)),
        Object::Terminal(id) => match terminal(*id, |t| t.number) {
            Some(n) => format!("/dev/tty{}", n),
            None => String::from("/dev/tty"),
        },
        Object::Pty(_, true) => String::from("/dev/ptmx"),
        Object::Pty(p, false) => format!("/dev/pts/{}", p.number),
        Object::Null | Object::Map(_) => String::from("/dev/null"),
        Object::Sound(_) => String::from("/dev/snd/pcmC0D0p"),
        Object::SoundCard => String::from("/dev/snd/controlC0"),
        Object::Zero => String::from("/dev/zero"),
        Object::Full => String::from("/dev/full"),
        Object::Random => String::from("/dev/urandom"),
        Object::PipeRead(p) | Object::PipeWrite(p) | Object::PipeBoth(p) => format!("pipe:[{}]", at(Arc::as_ptr(p) as *const u8)),
        Object::Unix(s) => format!("socket:[{}]", at(Arc::as_ptr(s) as *const u8)),
        Object::Socket(s) => format!("socket:[{}]", at(Arc::as_ptr(s) as *const u8)),
        Object::Event(_) => String::from("anon_inode:[eventfd]"),
        Object::Epoll(_) => String::from("anon_inode:[eventpoll]"),
        Object::Timer(_) => String::from("anon_inode:[timerfd]"),
        Object::Signals(_) => String::from("anon_inode:[signalfd]"),
        Object::Process(_) => String::from("anon_inode:[pidfd]"),
    }
}

// หมายเลขอุปกรณ์ (major << 8 | minor) แบบเดียวกับ Linux
pub fn device_number(object: &Object, name: &str) -> u64 {
    match object {
        Object::Null => 0x103,
        Object::SoundCard => 116 << 8,
        Object::Sound(_) => 116 << 8 | 16,
        Object::Zero => 0x105,
        Object::Full => 0x107,
        Object::Random if name.ends_with("urandom") => 0x109,
        Object::Random => 0x108,
        Object::Terminal(_) if name.ends_with("ptmx") => 0x502,
        Object::Terminal(id) => terminal(*id, |t| 0x400 | t.number as u64).unwrap_or(0x500),
        Object::Pty(p, _) => p.about().1,
        _ => 0,
    }
}

// path ที่เดินผ่านทางลัดใน /proc: /proc/self/cwd/x, /proc/self/fd/5/x และ /dev/fd/3 → ที่อยู่จริง None = ใช้ path เดิม
pub fn through(path: &str) -> Option<String> {
    if let Some(rest) = path.strip_prefix("dev/fd").filter(|r| r.is_empty() || r.starts_with('/')) {
        let path = format!("proc/self/fd{}", rest);
        return Some(through(&path).unwrap_or(path));
    }
    let mut parts = path.strip_prefix("proc/")?.splitn(3, '/');
    let (pid, what, rest) = (parts.next()?, parts.next()?, parts.next()?);
    match what {
        "cwd" | "root" => match node(&format!("proc/{}/{}", pid, what))? {
            Node::Link(_, Some(to)) => Some(fs::resolve(&to, rest)),
            _ => None,
        },
        "fd" => {
            let (number, rest) = rest.split_once('/')?;
            match node(&format!("proc/{}/fd/{}", pid, number))? {
                Node::Opened(Object::Folder { path, .. }) => Some(fs::resolve(&path, rest)),
                _ => None,
            }
        }
        _ => None,
    }
}
