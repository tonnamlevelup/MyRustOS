// linux_sound.rs — การ์ดเสียงของโปรแกรม Linux: /dev/snd แบบ ALSA (ส่วนหนึ่งของ linux.rs)
//
// แนวคิด OS:
// - บน Linux โปรแกรมส่งเสียงผ่านไฟล์อุปกรณ์ /dev/snd/pcmC0D0p ด้วยคำสั่ง ioctl: ต่อรองรูปแบบเสียง (hw_params) → ตั้งจังหวะ
//   (sw_params) → เตรียม → ส่งเสียงทีละก้อน (WRITEI) ไลบรารี libasound เป็นคนพูดภาษานี้ให้โปรแกรม
// - ต่อรอง = โปรแกรมส่ง "ช่วงที่รับได้" ของทุกค่ามา เราตัดช่วงให้เหลือเท่าที่ทำได้ แล้วส่งกลับ วนจนเหลือค่าเดียว
// - เรารับแบบเดียวคือ 48,000 เฟรม/วินาที สองช่อง 16 บิต (แบบเดียวกับตัวผสมเสียง) libasound แปลงแบบอื่นให้เอง (plug)
// - เสียงลงสายของโปรแกรมใน audio.rs: ผู้ใช้เห็นชื่อและปรับความดังได้ใน Settings > Sound เหมือนแอปของเรา
// - ส่งได้สองทาง: WRITEI (เคอร์เนลก๊อปให้) หรือ mmap (โปรแกรมเขียนลงวงแหวนเอง แล้วบอกว่าเขียนถึงไหนผ่าน SYNC_PTR)
// - "การ์ดเล่นถึงไหนแล้ว" คิดจากนาฬิกา: ตัวผสมเสียงหยิบเสียงไปล่วงหน้าทีละก้อนใหญ่ ถ้าบอกตามนั้นโปรแกรมจะคิดว่าส่งไม่ทัน
//   จึงใส่ความเงียบนำไว้ให้ตัวผสมหยิบไปก่อน (LEAD) เสียงจริงตามมาตามจังหวะนาฬิกา
//
// ยังไม่มี: ไมโครโฟน, ปุ่มปรับเสียงของการ์ด (mixer)

use super::*;
use crate::audio;

const RATE: u64 = audio::RATE as u64;
const LONGEST: u32 = 16_384; // รวมกับ LEAD แล้วไม่เกินที่สายหนึ่งของ audio.rs เก็บได้ (ครึ่งวินาที)
const LEAD: [usize; 2] = [6720, 1920]; // เฟรมเงียบนำ: การ์ดเพิ่งเริ่ม (audio.rs เติมล่วงหน้า 120 ms ทันที) / เล่นอย่างอื่นอยู่แล้ว
const ALREADY: u64 = 5760; // เสียงที่ผสมแล้วแต่ยังไม่ออกลำโพง
const EBADFD: i64 = 77;
const EBUSY: i64 = 16;

const OPEN: u32 = 0;
const SETUP: u32 = 1;
const PREPARED: u32 = 2;
const RUNNING: u32 = 3;
const DRY: u32 = 4; // XRUN: เสียงขาดช่วง โปรแกรมต้องเตรียมใหม่
const PAUSED: u32 = 6;

pub struct Pcm {
    inner: SpinLock<Inner>,
}

struct Inner {
    state: u32,
    stream: Option<u32>, // สายใน audio.rs
    period: u32,
    buffer: u32,
    start_at: u64, // ส่งมาครบเท่านี้แล้วเริ่มเล่นเอง
    wake_at: u64,  // ว่างเท่านี้ค่อยปลุกคนที่ poll
    boundary: u64, // ตัวนับวนกลับที่นี่
    sent: u64,
    from: u64,  // เวลา (นาโนวินาที) ที่เฟรม 0 เริ่มเล่น
    still: u64, // หยุดอยู่ที่เฟรมนี้ (เมื่อไม่ได้เล่น)
    ring: Option<Arc<fs::Handle>>, // วงแหวนที่โปรแกรมเขียนเอง (mmap)
}

impl Pcm {
    pub fn open() -> Arc<Pcm> {
        Arc::new(Pcm { inner: SpinLock::new(Inner { state: OPEN, stream: None, period: 0, buffer: 0, start_at: 1, wake_at: 1, boundary: 1 << 62, sent: 0, from: 0, still: 0, ring: None }) })
    }

    pub fn events(&self) -> u16 {
        let i = self.inner.lock();
        if i.gone() || i.state == DRY {
            return socket::FAILED | socket::OUT;
        }
        if matches!(i.state, PREPARED | RUNNING) && i.free() >= i.wake_at { socket::OUT } else { 0 }
    }

    // ส่งเสียง frames เฟรมจากหน่วยความจำของโปรแกรม
    fn write(&self, fd: u64, address: u64, frames: u64) -> Result<u64, i64> {
        let mut done = 0;
        while done < frames {
            let seen = tasks::event_count();
            let (stream, room) = {
                let i = self.inner.lock();
                if i.gone() {
                    return Err(-19); // ENODEV: การ์ดหายไปแล้ว
                }
                match (i.state, i.stream) {
                    (PREPARED | RUNNING, Some(s)) => (s, i.free()),
                    (PAUSED, Some(s)) => (s, 0),
                    (DRY, _) => return Err(-EPIPE),
                    _ => return Err(-EBADFD),
                }
            };
            let n = room.min(frames - done).min(2048);
            if n > 0 {
                let mut block = [0i16; 4096]; // ก๊อปออกมาก่อน: ห้ามแตะหน่วยความจำโปรแกรมขณะถือกุญแจของตัวผสมเสียง
                let bytes = user_slice(address + done * 4, n * 4).ok_or(-EFAULT)?;
                for (s, b) in block.iter_mut().zip(bytes.chunks_exact(2)) {
                    *s = i16::from_le_bytes([b[0], b[1]]);
                }
                drop(bytes);
                let mut i = self.inner.lock();
                let took = i.push(stream, &block[..n as usize * 2]).ok_or(-19i64)?;
                done += took;
                if i.state == PREPARED && i.sent >= i.start_at {
                    i.go(true);
                }
                if took > 0 {
                    continue;
                }
            }
            if is_nonblocking(fd) {
                return if done > 0 { Ok(done) } else { Err(-EAGAIN) };
            }
            // เต็มแล้วแต่ยังไม่ได้เริ่ม (โปรแกรมตั้ง start_threshold ไว้สูงกว่าที่เก็บได้): เริ่มเลย ไม่งั้นรอกันตลอดไป
            {
                let mut i = self.inner.lock();
                if i.state == PREPARED {
                    i.go(true);
                }
            }
            if let Err(e) = wait_on(seen, ticks() + 5, tasks::SOUND) {
                return if done > 0 { Ok(done) } else { Err(e) };
            }
        }
        Ok(done)
    }

    pub fn control(&self, fd: u64, request: u64, argument: u64) -> i64 {
        if request >> 8 & 0xFF != b'A' as u64 {
            return -25; // ENOTTY
        }
        let size = request >> 16 & 0x3FFF;
        let number = || user_slice(argument, 4).and_then(|b| u32_at(&b, 0));
        match (request & 0xFF, size) {
            (0x00, 4) => put(argument, &0x0002_000Fu32.to_le_bytes()), // รุ่นของภาษานี้: 2.0.15
            (0x01, 288) => put(argument, &pcm_info()),
            (0x02..=0x04, 4) => 0, // แบบของเวลาที่อยากได้: เราไม่ได้บอกเวลา
            (0x10, 608) => self.refine(argument, false),
            (0x11, 608) => self.refine(argument, true),
            // ช่องซ้าย/ขวาอยู่ตรงไหนในวงแหวน
            (0x32, 24) => match number() {
                Some(channel @ 0..=1) => put(argument + 8, &words(&[0, (channel as u64 * 16) | 32 << 32])),
                Some(_) => -EINVAL,
                None => -EFAULT,
            },
            (0x12, 0) => {
                let mut i = self.inner.lock();
                i.drop_stream();
                i.state = OPEN;
                0
            }
            (0x13, 136) => {
                let Some(b) = user_slice(argument, 136) else { return -EFAULT };
                let v = |at: usize| u64_at(&b, at).unwrap_or(0);
                let (wake, start) = (v(16), v(32));
                drop(b);
                let mut i = self.inner.lock();
                if i.state == OPEN {
                    return -EBADFD;
                }
                (i.wake_at, i.start_at) = (wake.min(i.buffer as u64).max(1), start.max(1));
                let boundary = i.boundary;
                drop(i);
                put(argument + 64, &boundary.to_le_bytes())
            }
            (0x20 | 0x24, 152) => {
                let i = self.inner.lock();
                let (played, waiting) = i.played();
                let mut b = [0u8; 152];
                b[0..4].copy_from_slice(&i.state.to_le_bytes());
                let now = clock(1).unwrap_or((0, 0));
                for (at, v) in [(24, now.0), (32, now.1), (40, i.sent % i.boundary), (48, played), (56, waiting + ALREADY), (64, i.free()), (72, i.buffer as u64)] {
                    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
                }
                drop(i);
                put(argument, &b)
            }
            (0x21, 8) => {
                let i = self.inner.lock();
                if !matches!(i.state, PREPARED | RUNNING | PAUSED) {
                    return -EBADFD;
                }
                let delay = i.played().1 + if i.state == RUNNING { ALREADY } else { 0 };
                drop(i);
                put(argument, &delay.to_le_bytes())
            }
            (0x22, 0) => if self.inner.lock().gone() { -19 } else { 0 },
            (0x23, 136) => {
                let Some(flags) = number() else { return -EFAULT };
                let Some((written, wake)) = user_slice(argument + 72, 16).and_then(|b| Some((u64_at(&b, 0)?, u64_at(&b, 8)?))) else { return -EFAULT };
                if flags & 2 == 0 {
                    self.take_ring(written); // โปรแกรมเขียนลงวงแหวนถึงตรงนี้แล้ว
                }
                let mut i = self.inner.lock();
                if flags & 4 == 0 {
                    i.wake_at = wake.min(i.buffer as u64).max(1); // โปรแกรมบอกค่าใหม่
                }
                let now = clock(1).unwrap_or((0, 0));
                let mut b = [0u8; 128];
                b[0..4].copy_from_slice(&i.state.to_le_bytes());
                for (at, v) in [(8, i.played().0), (16, now.0), (24, now.1), (64, i.sent % i.boundary), (72, i.wake_at)] {
                    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
                }
                drop(i);
                put(argument + 8, &b)
            }
            // เตรียม / เริ่มนับใหม่
            (0x40 | 0x41, 0) => {
                let mut i = self.inner.lock();
                let Some(stream) = i.stream else { return -EBADFD };
                i.go(false);
                audio::flush(stream);
                (i.sent, i.still, i.state) = (0, 0, PREPARED);
                0
            }
            (0x42, 0) => {
                let mut i = self.inner.lock();
                if i.state != PREPARED {
                    return -EBADFD;
                }
                if i.sent == 0 {
                    return -EPIPE; // ไม่มีเสียงให้เล่น
                }
                i.go(true);
                0
            }
            (0x43, 0) => {
                let mut i = self.inner.lock();
                let Some(stream) = i.stream else { return -EBADFD };
                i.go(false);
                audio::flush(stream);
                (i.sent, i.still, i.state) = (0, 0, SETUP);
                0
            }
            // เล่นที่ค้างให้หมดก่อน
            (0x44, 0) => {
                loop {
                    let seen = tasks::event_count();
                    let mut i = self.inner.lock();
                    if i.state == PREPARED && i.sent > 0 {
                        i.go(true);
                    }
                    if i.state != RUNNING || i.gone() || i.played().1 == 0 {
                        i.go(false);
                        i.state = SETUP;
                        return 0;
                    }
                    drop(i);
                    if is_nonblocking(fd) {
                        return -EAGAIN;
                    }
                    if let Err(e) = wait_on(seen, ticks() + 5, tasks::SOUND) {
                        return e;
                    }
                }
            }
            (0x45, 4) => {
                let mut i = self.inner.lock();
                match (i.state, argument as u32) {
                    (RUNNING, 1) => {
                        i.go(false);
                        i.state = PAUSED;
                        0
                    }
                    (PAUSED, 0) => {
                        i.go(true);
                        0
                    }
                    _ => -EBADFD,
                }
            }
            // libasound เห็นว่าเสียงขาดช่วง
            (0x48, 0) => {
                let mut i = self.inner.lock();
                if i.state == RUNNING {
                    i.go(false);
                    i.state = DRY;
                }
                0
            }
            (0x50, 24) => {
                let Some(b) = user_slice(argument, 24) else { return -EFAULT };
                let (address, frames) = (u64_at(&b, 8).unwrap_or(0), u64_at(&b, 16).unwrap_or(0));
                drop(b);
                match self.write(fd, address, frames.min(1 << 20)) {
                    Ok(n) => put(argument, &n.to_le_bytes()),
                    Err(e) => e,
                }
            }
            _ => -25,
        }
    }

    // ต่อรองรูปแบบเสียง: ตัดช่วงที่โปรแกรมให้มาจนเหลือที่เราทำได้ (decide = เลือกค่าเดียวแล้วเปิดสายเลย)
    fn refine(&self, address: u64, decide: bool) -> i64 {
        let Some(raw) = user_slice(address, 608).map(|b| b.to_vec()) else { return -EFAULT };
        let mut p = Parameters(raw);
        let changed = match p.narrow() {
            Some(c) => c,
            None => return -EINVAL,
        };
        if decide {
            // ยังเหลือหลายค่า: ก้อนเล็กสุด ที่เก็บใหญ่สุด
            let period = p.range(PERIOD_SIZE).0;
            let count = (p.range(BUFFER_SIZE).1 / period).max(2);
            p.set(PERIOD_SIZE, period, period);
            p.set(BUFFER_SIZE, period * count, period * count);
            if p.narrow().is_none() {
                return -EINVAL;
            }
            let mut i = self.inner.lock();
            if !matches!(i.state, OPEN | SETUP | PREPARED) {
                return -EBADFD;
            }
            i.drop_stream();
            let name = String::from(tasks::name());
            let name = name.split('.').next().unwrap_or("program");
            let Some(stream) = audio::open(name, audio::RATE, 2, tasks::current_process()) else { return -EBUSY };
            audio::set_paused(stream, true);
            (i.stream, i.period, i.buffer, i.state, i.sent, i.still, i.ring) = (Some(stream), period, period * count, SETUP, 0, 0, None);
            (i.wake_at, i.start_at, i.boundary) = (period as u64, 1, i.buffer as u64);
            while i.boundary * 2 <= i64::MAX as u64 - i.buffer as u64 {
                i.boundary *= 2;
            }
        }
        for (at, v) in [(REQUESTED, 0), (REQUESTED + 4, changed), (520, 3 | 0x100 | 0x1_0000 | 0x8_0000), (524, 16), (528, RATE as u32), (532, 1), (536, 0), (540, 0)] {
            p.0[at..at + 4].copy_from_slice(&u32::to_le_bytes(v));
        }
        put(address, &p.0)
    }
}

impl Pcm {
    // โปรแกรมขอวงแหวนมาเขียนเอง (mmap ที่ตำแหน่ง 0) หน้าสถานะ (ตำแหน่งอื่น) ไม่มี: libasound ใช้ SYNC_PTR แทน
    pub fn ring(&self, offset: u64, length: u64) -> Result<Arc<fs::Handle>, i64> {
        let mut i = self.inner.lock();
        let size = (i.buffer as u64 * 4).next_multiple_of(PAGE);
        if offset != 0 || i.buffer == 0 || length > size {
            return Err(-EINVAL);
        }
        if let Some(r) = &i.ring {
            return Ok(r.clone());
        }
        let ring = Arc::new(fs::open_nameless().map_err(errno)?);
        ring.set_len(size as usize).map_err(errno)?;
        i.ring = Some(ring.clone());
        Ok(ring)
    }

    // เอาเฟรมใหม่ในวงแหวน (จนถึงตัวนับ written) ส่งต่อให้ตัวผสมเสียง
    fn take_ring(&self, written: u64) {
        let mut i = self.inner.lock();
        let (Some(ring), Some(stream)) = (i.ring.clone(), i.stream) else { return };
        let mut left = (written % i.boundary + i.boundary - i.sent % i.boundary) % i.boundary;
        if left > i.free() || !matches!(i.state, PREPARED | RUNNING | PAUSED) {
            return; // ถอยหลังหรือเกินที่ว่าง: ไม่ใช่ข้อมูลใหม่
        }
        while left > 0 {
            let at = i.sent % i.buffer as u64;
            let n = left.min(i.buffer as u64 - at).min(2048);
            let mut bytes = [0u8; 8192];
            if ring.read(at as usize * 4, &mut bytes[..n as usize * 4]).is_err() {
                return;
            }
            let mut block = [0i16; 4096];
            for (s, b) in block.iter_mut().zip(bytes.chunks_exact(2)) {
                *s = i16::from_le_bytes([b[0], b[1]]);
            }
            match i.push(stream, &block[..n as usize * 2]) {
                Some(took @ 1..) => left -= took,
                _ => {
                    // ตัวผสมเสียงรับไม่ไหว (การ์ดเดินช้ากว่านาฬิกา): ข้ามไป นับว่าเล่นแล้ว
                    i.sent += left;
                    return;
                }
            }
        }
    }
}

impl Drop for Pcm {
    fn drop(&mut self) {
        self.inner.lock().drop_stream();
    }
}

fn lead(stream: u32, frames: usize) {
    for _ in 0..frames / 480 {
        audio::write(stream, &[0; 960]);
    }
}

impl Inner {
    // (เล่นไปถึงเฟรมไหนแล้ว, รออยู่กี่เฟรม)
    fn played(&self) -> (u64, u64) {
        let at = if self.state == RUNNING { self.clock() } else { self.still }.min(self.sent);
        (at % self.boundary, self.sent - at)
    }

    fn clock(&self) -> u64 {
        ((crate::pic::nanoseconds().saturating_sub(self.from)) as u128 * RATE as u128 / 1_000_000_000) as u64
    }

    // ให้นาฬิกาของการ์ดอยู่ที่เฟรมนี้ตอนนี้
    fn set_clock(&mut self, frame: u64) {
        self.from = crate::pic::nanoseconds().saturating_sub((frame as u128 * 1_000_000_000 / RATE as u128) as u64);
    }

    // ส่งต่อให้ตัวผสมเสียง คืนจำนวนเฟรมที่รับไป
    fn push(&mut self, stream: u32, samples: &[i16]) -> Option<u64> {
        if self.state == RUNNING && self.clock() > self.sent {
            // โปรแกรมส่งมาไม่ทันแต่ไม่ได้สนใจ: ต่อจากตรงนี้ เว้นระยะนำใหม่
            self.set_clock(self.sent);
            if audio::queued(stream) == 0 {
                lead(stream, LEAD[1]);
            }
        }
        let took = audio::write(stream, samples)? as u64 / 2;
        self.sent += took;
        Some(took)
    }

    fn free(&self) -> u64 {
        (self.buffer as u64).saturating_sub(self.played().1)
    }

    // การ์ดหรือหูฟังหายไปกลางทาง (audio.rs ปิดสายทิ้ง)
    fn gone(&self) -> bool {
        self.stream.is_some_and(|s| !audio::exists(s))
    }

    fn go(&mut self, on: bool) {
        let Some(s) = self.stream else { return };
        if on && self.state != RUNNING {
            if self.still == 0 {
                // เริ่มใหม่: ความเงียบนำต้องมาก่อนเสียงที่ส่งมารอไว้
                audio::put_first(s, LEAD[audio::playing() as usize]);
            }
            self.set_clock(self.still);
            self.state = RUNNING;
        } else if !on && self.state == RUNNING {
            self.still = self.clock().min(self.sent);
        }
        audio::set_paused(s, !on);
    }

    fn drop_stream(&mut self) {
        if let Some(s) = self.stream.take() {
            audio::close(s);
        }
    }
}

// ---------- hw_params ----------

// struct snd_pcm_hw_params: หน้ากากสามชุด (ชุดละ 256 บิต) ที่ 4, ช่วงของตัวเลข 12 ค่า (ค่าละ 12 ไบต์: ต่ำสุด สูงสุด ธง) ที่ 260
struct Parameters(Vec<u8>);

const REQUESTED: usize = 512; // rmask, cmask
const SAMPLE_BITS: usize = 0;
const FRAME_BITS: usize = 1;
const CHANNELS: usize = 2;
const SPEED: usize = 3;
const PERIOD_TIME: usize = 4;
const PERIOD_SIZE: usize = 5;
const PERIOD_BYTES: usize = 6;
const PERIODS: usize = 7;
const BUFFER_TIME: usize = 8;
const BUFFER_SIZE: usize = 9;
const BUFFER_BYTES: usize = 10;

impl Parameters {
    fn word(&self, at: usize) -> u32 {
        u32_at(&self.0, at).unwrap_or(0)
    }

    fn store(&mut self, at: usize, v: u32) {
        self.0[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    // ช่วงแบบรวมปลาย (ปลายที่โปรแกรมบอกว่า "ไม่รวม" ขยับเข้าให้แล้ว)
    fn range(&self, which: usize) -> (u32, u32) {
        let at = 260 + which * 12;
        let flags = self.word(at + 8);
        (self.word(at).saturating_add(flags & 1), self.word(at + 4).saturating_sub(flags >> 1 & 1))
    }

    fn set(&mut self, which: usize, low: u32, high: u32) {
        let at = 260 + which * 12;
        self.store(at, low);
        self.store(at + 4, high);
        self.store(at + 8, 4); // จำนวนเต็ม รวมปลายทั้งสอง
    }

    // ตัดช่วงนี้ให้อยู่ใน low..=high คืน None = ไม่เหลืออะไร
    fn limit(&mut self, which: usize, low: u64, high: u64) -> Option<bool> {
        let (a, b) = self.range(which);
        let (c, d) = (a.max(low.min(u32::MAX as u64) as u32), b.min(high.min(u32::MAX as u64) as u32));
        if c > d {
            return None;
        }
        if (a, b) != (c, d) {
            self.set(which, c, d);
        }
        Some((a, b) != (c, d))
    }

    // คืนบิตของค่าที่เปลี่ยนไป None = ตกลงกันไม่ได้
    fn narrow(&mut self) -> Option<u32> {
        let before = self.0.clone();
        // วิธีส่ง: วงแหวน (บิต 0) หรือ WRITEI (บิต 3), ตัวเลข: S16_LE (บิต 2), แบบย่อย: ปกติ (บิต 0)
        for (mask, bits) in [(0, 0b1001), (1, 0b100), (2, 1)] {
            let at = 4 + mask * 32;
            let left = self.word(at) & bits;
            if left == 0 {
                return None;
            }
            self.0[at..at + 32].fill(0);
            self.store(at, left);
        }
        for (which, v) in [(SAMPLE_BITS, 16), (FRAME_BITS, 32), (CHANNELS, 2), (SPEED, RATE)] {
            self.limit(which, v, v)?;
        }
        self.limit(PERIOD_SIZE, 64, 8192)?;
        self.limit(PERIODS, 2, 64)?;
        self.limit(BUFFER_SIZE, 128, LONGEST as u64)?;
        // ค่าเหล่านี้ผูกกันหมด: แก้ตัวหนึ่งแล้วตัวอื่นแคบตาม วนจนนิ่ง
        for _ in 0..40 {
            let mut moved = false;
            for (size, bytes, time) in [(PERIOD_SIZE, PERIOD_BYTES, PERIOD_TIME), (BUFFER_SIZE, BUFFER_BYTES, BUFFER_TIME)] {
                let (a, b) = self.range(bytes);
                moved |= self.limit(size, (a as u64).div_ceil(4), b as u64 / 4)?;
                let (a, b) = self.range(time); // ไมโครวินาที
                moved |= self.limit(size, (a as u64 * RATE) / 1_000_000, (b as u64 * RATE).div_ceil(1_000_000))?;
                let (a, b) = self.range(size);
                moved |= self.limit(bytes, a as u64 * 4, b as u64 * 4)?;
                moved |= self.limit(time, a as u64 * 1_000_000 / RATE, (b as u64 * 1_000_000).div_ceil(RATE))?;
            }
            let ((a, b), (c, d), (e, f)) = (self.range(PERIOD_SIZE), self.range(PERIODS), self.range(BUFFER_SIZE));
            let [a, b, c, d, e, f] = [a, b, c, d, e, f].map(|v| v as u64);
            moved |= self.limit(BUFFER_SIZE, a * c, b * d)?;
            moved |= self.limit(PERIOD_SIZE, e.div_ceil(d), f / c)?;
            moved |= self.limit(PERIODS, e.div_ceil(b), f / a)?;
            if !moved {
                break;
            }
        }
        // บิต 0-2 = หน้ากาก, 8-19 = ช่วง
        let differs = |from: usize, length: usize| before[from..from + length] != self.0[from..from + length];
        let masks = (0..3).filter(|&i| differs(4 + i * 32, 32)).map(|i| 1u32 << i).sum::<u32>();
        Some(masks | (0..12).filter(|&i| differs(260 + i * 12, 12)).map(|i| 1u32 << (8 + i)).sum::<u32>())
    }
}

// ---------- ข้อมูลของการ์ด (/dev/snd/controlC0) ----------

fn text(b: &mut [u8], at: usize, room: usize, text: &str) {
    let n = text.len().min(room - 1);
    b[at..at + n].copy_from_slice(&text.as_bytes()[..n]);
}

fn pcm_info() -> [u8; 288] {
    let mut b = [0u8; 288];
    text(&mut b, 16, 64, "MyRustOS");
    text(&mut b, 80, 80, "My Rust OS mixer");
    text(&mut b, 160, 32, "subdevice #0");
    for at in [200, 204] {
        b[at..at + 4].copy_from_slice(&8u32.to_le_bytes()); // เปิดพร้อมกันได้ 8 สาย: ตัวผสมเสียงรวมให้
    }
    b
}

pub fn card_control(request: u64, argument: u64) -> i64 {
    if request >> 8 & 0xFF != b'U' as u64 {
        return -25;
    }
    match (request & 0xFF, request >> 16 & 0x3FFF) {
        (0x00, 4) => put(argument, &0x0002_0008u32.to_le_bytes()),
        (0x01, 376) => {
            let mut b = [0u8; 376];
            text(&mut b, 8, 16, "MyRustOS");
            text(&mut b, 24, 16, "MyRustOS");
            text(&mut b, 40, 32, "My Rust OS mixer");
            text(&mut b, 72, 80, &audio::info().card);
            text(&mut b, 168, 80, "My Rust OS mixer");
            put(argument, &b)
        }
        (0x10, 80) => put(argument + 8, &[0u8; 8]), // ปุ่มปรับเสียง: ไม่มี (ผู้ใช้ปรับจากแถบบน)
        (0x16, 4) => 0,
        // อุปกรณ์ถัดไปของการ์ดนี้: -1 → 0 → หมด
        (0x30, 4) => match user_slice(argument, 4).and_then(|b| u32_at(&b, 0)) {
            Some(n) => put(argument, &(if n as i32 == -1 { 0i32 } else { -1 }).to_le_bytes()),
            None => -EFAULT,
        },
        (0x31, 288) => match user_slice(argument, 12).map(|b| (u32_at(&b, 0).unwrap_or(1), u32_at(&b, 8).unwrap_or(1))) {
            Some((0, 0)) => put(argument, &pcm_info()),
            Some(_) => -ENOENT, // ไมโครโฟนไม่มี
            None => -EFAULT,
        },
        (0x32, 4) => 0,
        (0x40, 4) => put(argument, &(-1i32).to_le_bytes()), // MIDI: ไม่มี
        (0xD1, 4) => put(argument, &0u32.to_le_bytes()),
        _ => -25,
    }
}
