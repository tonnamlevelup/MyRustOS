// audio.rs — ระบบเสียงของ OS: ตัวผสมเสียง (mixer) + งานเบื้องหลังที่ป้อนการ์ดเสียง
//
// แนวคิด OS:
// - การ์ดเสียงมีสายเดียว แต่หลายโปรแกรมอยากส่งเสียงพร้อมกัน: OS รับเสียงของแต่ละโปรแกรมไว้คนละสาย (stream)
//   แล้ว "บวก" ตัวเลขของทุกสายเข้าด้วยกันก่อนส่งให้การ์ด (หน้าที่เดียวกับ PipeWire/PulseAudio บน Linux)
// - การ์ดทำงานที่ 48,000 เฟรมต่อวินาทีเสมอ เพลงส่วนใหญ่เป็น 44,100 ต้อง "คำนวณจุดที่อยู่ระหว่างกลาง" (resample)
//   เราใช้ตัวกรอง windowed-sinc 32 จุด: เสียงใสกว่าการลากเส้นตรงระหว่างจุดมาก
// - งาน "audio" ตื่นทุก 20 ms เติมบัฟเฟอร์ล่วงหน้า ~120 ms ไม่มีใครส่งเสียง = ปิด DMA แล้วหลับ
// - ไม่มีการ์ด = open คืน None (sound.rs ใช้ PC speaker แทน)

use crate::hda::{Hda, Jack};
use crate::spin::SpinLock;
use crate::{bt_audio, tasks};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU8, Ordering};

pub const RATE: u32 = 48_000;
const AHEAD: u64 = 5760; // เติมล่วงหน้า 120 ms
const SILENCE: [[i16; 2]; 256] = [[0, 0]; 256];
const TAPS: usize = 32;
const PHASES: usize = 256;

pub struct Stream {
    pub id: u32,
    pid: u32, // โปรแกรม user เจ้าของ (0 = เคอร์เนล)
    uid: u32,
    pub name: String,
    rate: u32,
    channels: usize,
    data: Vec<[i16; 2]>, // เฟรมที่รอเล่น data[..start] ใช้ไปแล้ว
    start: usize,
    fraction: u32, // ตำแหน่งย่อยระหว่างสองเฟรม (0 .. 2^32)
    filter: Option<Box<[f32]>>, // None = 48 kHz อยู่แล้ว ก๊อปได้เลย
    pub volume: u8,
    gain: f32, // ความดังจริงตอนนี้ (ไล่ไปหาเป้าหมายทีละนิด กันเสียงแป๊ก)
    paused: bool,
    closing: bool,
    pub level: u8, // ความแรงล่าสุด 0-100 (แถบในหน้า Sound)
}

struct Mixer {
    streams: Vec<Stream>,
    gain: f32,
    card: String,
    jacks: Vec<(Jack, Option<bool>)>,
    on: Vec<bool>,
}

static MIXER: SpinLock<Mixer> = SpinLock::new(Mixer { streams: Vec::new(), gain: 0.0, card: String::new(), jacks: Vec::new(), on: Vec::new() });
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
static VOLUME: AtomicU8 = AtomicU8::new(60);
static MUTED: AtomicU8 = AtomicU8::new(0);
static OUTPUT: AtomicU8 = AtomicU8::new(0); // 0 = เลือกเอง, n = รูที่ n-1
pub static LATE: AtomicU32 = AtomicU32::new(0); // เติมบัฟเฟอร์ไม่ทันกี่ครั้ง (= เสียงสะดุดเพราะเรา)
static PLAYING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static READY: AtomicU8 = AtomicU8::new(0); // 0 = กำลังหา, 1 = มีการ์ด, 2 = ไม่มี

// ---------- คณิตศาสตร์เล็ก ๆ (no_std ไม่มี sin/exp ให้) ----------

pub fn sin(x: f64) -> f64 {
    const PI: f64 = core::f64::consts::PI;
    let turns = x / (2.0 * PI);
    let mut r = (turns - (turns as i64) as f64) * 2.0 * PI; // เหลือ -2π..2π
    if r > PI {
        r -= 2.0 * PI;
    } else if r < -PI {
        r += 2.0 * PI;
    }
    if r > PI / 2.0 {
        r = PI - r;
    } else if r < -PI / 2.0 {
        r = -PI - r;
    }
    let s = r * r;
    // อนุกรม Taylor ในช่วง ±π/2: พลาดไม่ถึงหนึ่งในร้อยล้าน
    r * (1.0 - s / 6.0 * (1.0 - s / 20.0 * (1.0 - s / 42.0 * (1.0 - s / 72.0 * (1.0 - s / 110.0 * (1.0 - s / 156.0))))))
}

fn cos(x: f64) -> f64 {
    sin(x + core::f64::consts::FRAC_PI_2)
}

// ตารางตัวกรอง: PHASES แถว แถวละ TAPS ค่า แถวที่ p = ค่าสำหรับจุดที่อยู่ p/PHASES ระหว่างสองเฟรม
fn make_filter(rate: u32) -> Box<[f32]> {
    const PI: f64 = core::f64::consts::PI;
    // เสียงที่ละเอียดกว่าการ์ด (เช่น 96 kHz) ต้องตัดความถี่ที่การ์ดเล่นไม่ได้ทิ้งก่อน ไม่งั้นกลายเป็นเสียงแปลกปลอม
    let cutoff = 0.94 * if rate > RATE { RATE as f64 / rate as f64 } else { 1.0 };
    let half = (TAPS / 2) as f64;
    let mut table = Vec::with_capacity((PHASES + 1) * TAPS);
    for p in 0..=PHASES { // แถวเกินมาหนึ่ง ไว้เฉลี่ยกับแถวก่อนหน้า
        let row = table.len();
        let mut sum = 0.0;
        for t in 0..TAPS {
            let x = t as f64 - (half - 1.0) - p as f64 / PHASES as f64;
            let sinc = if x == 0.0 { cutoff } else { sin(PI * x * cutoff) / (PI * x) };
            let w = x / half;
            let window = if w <= -1.0 || w >= 1.0 { 0.0 } else { 0.42 + 0.5 * cos(PI * w) + 0.08 * cos(2.0 * PI * w) };
            table.push((sinc * window) as f32);
            sum += sinc * window;
        }
        for v in &mut table[row..] {
            *v /= sum as f32; // ผลรวมต้องเป็น 1 พอดี ไม่งั้นความดังแกว่ง
        }
    }
    table.into_boxed_slice()
}

// ---------- ฝั่งคนส่งเสียง ----------

pub fn ready() -> bool {
    READY.load(Ordering::Relaxed) == 1 || bt_audio::connected()
}

// เปิดสายใหม่ (None = ไม่มีการ์ดเสียง หรือสายเต็ม)
pub fn open(name: &str, rate: u32, channels: usize, pid: u32) -> Option<u32> {
    if !ready() || !(4000..=192_000).contains(&rate) || !(1..=2).contains(&channels) {
        return None;
    }
    let filter = (rate != RATE).then(|| make_filter(rate)); // คำนวณก่อนถือกุญแจ
    let uid = tasks::cred().uid;
    let mut m = MIXER.lock();
    if m.streams.len() >= 32 || (pid != 0 && m.streams.iter().filter(|s| s.pid == pid).count() >= 8) {
        return None;
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    m.streams.push(Stream {
        id,
        pid,
        uid,
        name: String::from(name),
        rate,
        channels,
        data: alloc::vec![[0, 0]; if rate == RATE { 0 } else { TAPS / 2 - 1 }], // ตัวกรองต้องมองย้อนหลัง
        start: 0,
        fraction: 0,
        filter,
        volume: 100,
        gain: 1.0,
        paused: false,
        closing: false,
        level: 0,
    });
    Some(id)
}

fn with_stream<R>(id: u32, f: impl FnOnce(&mut Stream) -> R) -> Option<R> {
    MIXER.lock().streams.iter_mut().find(|s| s.id == id).map(f)
}

// สายนี้เป็นของโปรแกรมนี้ไหม (system call ต้องเช็กก่อนทุกครั้ง)
pub fn owned(id: u32, pid: u32) -> bool {
    with_stream(id, |s| s.pid == pid).unwrap_or(false)
}

// ใส่เสียงเท่าที่มีที่ว่าง (เก็บได้ครึ่งวินาที) คืนจำนวนตัวเลขที่รับไป None = สายปิดแล้ว
pub fn write(id: u32, samples: &[i16]) -> Option<usize> {
    with_stream(id, |s| {
        let queued = s.data.len() - s.start;
        let room = (s.rate as usize / 2 + TAPS).saturating_sub(queued);
        let n = (samples.len() / s.channels).min(room);
        s.push(&samples[..n * s.channels]);
        n * s.channels
    })
}

// ความเงียบ frames เฟรมนำหน้าทุกอย่างที่รออยู่
pub fn put_first(id: u32, frames: usize) {
    with_stream(id, |s| {
        s.data.drain(..s.start);
        s.start = 0;
        s.data.splice(0..0, core::iter::repeat_n([0, 0], frames));
    });
}

// การ์ดกำลังเดินอยู่ไหม (เติมล่วงหน้าไว้แล้ว)
pub fn playing() -> bool {
    PLAYING.load(Ordering::Relaxed)
}

// ใส่จนหมด รอถ้าเต็ม คืน false = สายปิด/ถูกสั่งหยุด (เรียกจากงานเบื้องหลังเท่านั้น)
pub fn write_all(id: u32, mut samples: &[i16]) -> bool {
    while !samples.is_empty() {
        if tasks::should_stop() {
            return false;
        }
        match write(id, samples) {
            None => return false,
            Some(0) => tasks::sleep(3),
            Some(n) => samples = &samples[n..],
        }
    }
    true
}

// เสียงสั้นที่เตรียมไว้ครบแล้ว (beep): ใส่ทั้งก้อน เล่นหมดแล้วสายปิดเอง
pub fn play_once(name: &str, samples: &[i16]) -> bool {
    let Some(id) = open(name, RATE, 1, 0) else { return false };
    with_stream(id, |s| {
        s.push(samples);
        s.closing = true;
    });
    true
}

// เสียงติ๊งสั้น ๆ ให้รู้ว่าตอนนี้ดังแค่ไหน (ตอนปรับความดัง)
pub fn blip() {
    let samples: Vec<i16> = (0..3600).map(|i| (sin(i as f64 * 0.0864) * 9000.0 * (1.0 - i as f64 / 3600.0)) as i16).collect();
    play_once("Volume", &samples);
}

// ลำโพงซ้ายแล้วขวา (ปุ่ม Test)
pub fn test_speakers() -> String {
    let Some(id) = open("Speaker test", RATE, 2, 0) else { return String::new() };
    for (left, step) in [(true, 0.0576), (false, 0.0864)] {
        let mut samples = Vec::new();
        for i in 0..36_000 {
            let edge = (i.min(35_999 - i) as f64 / 480.0).min(1.0);
            let v = (sin(i as f64 * step) * 11000.0 * edge) as i16;
            samples.extend(if left { [v, 0] } else { [0, v] });
        }
        write_all(id, &samples);
    }
    finish(id);
    String::new()
}

// เฟรมที่ยังไม่ได้เล่น (เครื่องเล่นใช้บอกว่าเพลงถึงวินาทีไหนแล้ว)
pub fn queued(id: u32) -> usize {
    with_stream(id, |s| s.data.len() - s.start).unwrap_or(0)
}

pub fn level(id: u32) -> u8 {
    with_stream(id, |s| s.level).unwrap_or(0)
}

pub fn exists(id: u32) -> bool {
    with_stream(id, |_| ()).is_some()
}

pub fn set_paused(id: u32, paused: bool) {
    with_stream(id, |s| s.paused = paused);
}

pub fn set_stream_volume(id: u32, volume: u8) {
    with_stream(id, |s| s.volume = volume.min(100));
}

// ทิ้งเสียงที่ค้าง (เลื่อนเพลง)
pub fn flush(id: u32) {
    with_stream(id, |s| {
        s.data.truncate(s.start);
        let keep = if s.filter.is_some() { TAPS / 2 - 1 } else { 0 };
        s.data = alloc::vec![[0, 0]; keep];
        s.start = 0;
        s.fraction = 0;
    });
}

// ไม่มีเสียงเพิ่มแล้ว: เล่นที่ค้างให้หมดแล้วปิดเอง
pub fn finish(id: u32) {
    with_stream(id, |s| {
        if s.filter.is_some() {
            s.data.extend([[0, 0]; TAPS / 2]); // ดันหางเพลงให้ผ่านตัวกรองจนหมด
        }
        s.closing = true;
        s.paused = false;
    });
}

pub fn close(id: u32) {
    MIXER.lock().streams.retain(|s| s.id != id);
}

// โปรแกรมจบ: ปิดทุกสายที่มันลืมปิด ส่วนสายที่สั่ง finish ไว้แล้วให้เล่นจนจบ
pub fn forget(pid: u32) {
    MIXER.lock().streams.retain(|s| s.pid != pid || s.closing);
}

// ---------- ความดังรวมและข้อมูลสำหรับหน้าจอ ----------

pub fn volume() -> u8 {
    VOLUME.load(Ordering::Relaxed)
}

pub fn muted() -> bool {
    MUTED.load(Ordering::Relaxed) != 0
}

pub fn set_volume(volume: u8) {
    VOLUME.store(volume.min(100), Ordering::Relaxed);
    MUTED.store(0, Ordering::Relaxed);
}

pub fn set_muted(on: bool) {
    MUTED.store(on as u8, Ordering::Relaxed);
}

pub fn set_output(choice: u8) {
    OUTPUT.store(choice, Ordering::Relaxed);
}

const SETTINGS_FILE: &str = "sound.cfg";

// ความดังเป็นของแต่ละคน จำในบ้านของเขา
pub fn load_settings() {
    let path = crate::fs::join(&crate::users::home(), SETTINGS_FILE);
    let text = crate::fs::FS.lock().read(&path).map(|d| String::from_utf8_lossy(&d).into_owned()).unwrap_or_default();
    let value = |name: &str| text.lines().filter_map(|l| l.split_once('=')).find(|(k, _)| *k == name).and_then(|(_, v)| v.trim().parse::<u8>().ok());
    set_volume(value("volume").unwrap_or(60));
    set_muted(value("muted") == Some(1));
    set_output(value("output").unwrap_or(0));
}

pub fn save_settings() {
    let text = alloc::format!("volume={}\nmuted={}\noutput={}\n", volume(), muted() as u8, OUTPUT.load(Ordering::Relaxed));
    let path = crate::fs::join(&crate::users::home(), SETTINGS_FILE);
    let _ = crate::fs::FS.lock().write(&path, text.as_bytes(), false);
}

#[derive(Clone, PartialEq, Default)]
pub struct Info {
    pub card: String, // ว่าง = ไม่มีการ์ดเสียง
    pub wireless: Option<(String, bool)>, // หูฟัง Bluetooth ที่ต่ออยู่ (ชื่อ, เสียงออกทางนี้ไหม)
    pub outputs: Vec<(&'static str, Option<bool>, bool)>, // (ชื่อ, เสียบอยู่ไหม, ใช้อยู่ไหม)
    pub choice: u8,
    pub volume: u8,
    pub muted: bool,
    pub streams: Vec<(u32, String, u8, u8)>, // (สาย, ชื่อ, ความดัง, ระดับตอนนี้) เฉพาะของผู้ใช้คนนี้
}

pub fn info() -> Info {
    let uid = tasks::cred().uid;
    let m = MIXER.lock();
    Info {
        card: m.card.clone(),
        wireless: bt_audio::name().map(|n| (n, wireless())),
        outputs: m.jacks.iter().enumerate().map(|(i, (j, plugged))| (j.name(), *plugged, m.on.get(i) == Some(&true))).collect(),
        choice: OUTPUT.load(Ordering::Relaxed),
        volume: volume(),
        muted: muted(),
        streams: m.streams.iter().filter(|s| s.uid == uid).map(|s| (s.id, s.name.clone(), s.volume, s.level)).collect(),
    }
}

// ---------- ผสมเสียง ----------

// หูคนได้ยินแบบทวีคูณ: ยกกำลังสองให้เลื่อนแถบแล้วรู้สึกว่าดังขึ้นสม่ำเสมอ
fn loudness(percent: u8) -> f32 {
    let v = percent as f32 / 100.0;
    v * v
}

impl Stream {
    fn push(&mut self, samples: &[i16]) {
        if self.start > 8192 {
            self.data.drain(..self.start);
            self.start = 0;
        }
        if self.channels == 1 {
            self.data.extend(samples.iter().map(|&s| [s, s]));
        } else {
            self.data.extend(samples.chunks_exact(2).map(|p| [p[0], p[1]]));
        }
    }

    // บวกเสียงของสายนี้ลงใน out คืน true = เล่นหมดและขอปิดแล้ว
    fn mix(&mut self, out: &mut [[f32; 2]]) -> bool {
        let target = if self.paused { 0.0 } else { loudness(self.volume) };
        if self.paused && self.gain == 0.0 {
            self.level = 0;
            return false;
        }
        let step = (target - self.gain) / out.len() as f32;
        let mut gain = self.gain;
        let mut peak = 0f32;
        let mut ended = false;
        // เดินหน้าทีละ rate/48000 เฟรมต่อหนึ่งเฟรมของการ์ด (จุดคงที่ 32.32 ไม่มีค่าสะสมคลาดเคลื่อน)
        let advance = ((self.rate as u64) << 32) / RATE as u64;
        for o in out.iter_mut() {
            let frame = match &self.filter {
                None => match self.data.get(self.start) {
                    Some(f) => [f[0] as f32, f[1] as f32],
                    None => {
                        ended = true;
                        break;
                    }
                },
                Some(filter) => {
                    let Some(window) = self.data.get(self.start..self.start + TAPS) else {
                        ended = true;
                        break;
                    };
                    let phase = (self.fraction >> 24) as usize; // 256 แถว = 8 บิตบน
                    let between = (self.fraction & 0xFF_FFFF) as f32 / 16_777_216.0; // อยู่ระหว่างสองแถวเท่าไร
                    let (row, after) = filter[phase * TAPS..(phase + 2) * TAPS].split_at(TAPS);
                    let mut sum = [0f32; 2];
                    for ((f, a), b) in window.iter().zip(row).zip(after) {
                        let k = a + (b - a) * between;
                        sum[0] += f[0] as f32 * k;
                        sum[1] += f[1] as f32 * k;
                    }
                    sum
                }
            };
            let position = self.fraction as u64 + advance;
            self.fraction = position as u32;
            self.start += (position >> 32) as usize;
            gain += step;
            o[0] += frame[0] * gain;
            o[1] += frame[1] * gain;
            peak = peak.max(frame[0] * gain).max(-frame[0] * gain).max(frame[1] * gain);
        }
        self.start = self.start.min(self.data.len());
        self.gain = target;
        self.level = (peak * 100.0 / 32768.0).min(100.0) as u8;
        ended && self.closing
    }
}

// เสียงรวมชุดถัดไป คืน false = ไม่มีใครส่งเสียงเลย (out เป็นศูนย์)
pub fn mix(out: &mut [[i16; 2]]) -> bool {
    let mut sum = [[0f32; 2]; 480];
    let mut m = MIXER.lock();
    let target = if muted() { 0.0 } else { loudness(volume()) };
    let mut any = false;
    for part in out.chunks_mut(480) {
        let sum = &mut sum[..part.len()];
        sum.fill([0.0; 2]);
        any |= m.streams.iter().any(|s| !s.paused || s.gain > 0.0);
        m.streams.retain_mut(|s| !s.mix(sum));
        let step = (target - m.gain) / part.len() as f32;
        for (o, s) in part.iter_mut().zip(sum.iter()) {
            m.gain += step;
            // as i16 ของ Rust "อิ่มตัว" เอง: เกิน 32767 ก็หยุดที่ 32767 ไม่วนกลับเป็นค่าลบ
            *o = [(s[0] * m.gain) as i16, (s[1] * m.gain) as i16];
        }
        m.gain = target;
    }
    any
}

// ---------- งาน "audio" ----------

// รูไหนควรมีเสียง: เลือกเอง หรืออัตโนมัติ (มีหูฟังเสียบ = เฉพาะหูฟัง, ไม่มี = ช่องที่เหลือทุกช่อง)
fn choose(jacks: &[(Jack, Option<bool>)], choice: u8) -> Vec<bool> {
    if choice > 0 && (choice as usize) <= jacks.len() {
        return (0..jacks.len()).map(|i| i + 1 == choice as usize).collect();
    }
    let plugged = jacks.iter().any(|j| *j == (Jack::Headphones, Some(true)));
    jacks.iter().map(|(j, sense)| if plugged { *j == Jack::Headphones && *sense == Some(true) } else { true }).collect()
}

// เสียงควรไปหูฟังไร้สายไหม: ต่ออยู่ และผู้ใช้ไม่ได้เลือกรูของการ์ดไว้เอง
fn wireless() -> bool {
    bt_audio::connected() && (OUTPUT.load(Ordering::Relaxed) == 0 || READY.load(Ordering::Relaxed) != 1)
}

// มีสายที่กำลังส่งเสียงอยู่ไหม
pub fn active() -> bool {
    MIXER.lock().streams.iter().any(|s| !s.paused || s.gain > 0.0)
}

pub fn run() -> String {
    tasks::set_realtime(true);
    let mut card = Hda::detect();
    match &card {
        Some(card) => {
            serial_println!("audio: {}", card.name);
            MIXER.lock().card = card.name.clone();
            READY.store(1, Ordering::Relaxed);
        }
        None => {
            READY.store(2, Ordering::Relaxed);
            serial_println!("audio: no sound card");
        }
    }
    loop {
        if wireless() {
            bt_audio::play(wireless);
        } else if let Some(card) = &mut card {
            play_card(card);
        } else {
            // ไม่มีอะไรเล่นเสียงได้ (หูฟังเพิ่งหลุด): ปิดทุกสาย โปรแกรมจะได้ไม่รอตลอดไป
            MIXER.lock().streams.clear();
            tasks::sleep(20);
        }
    }
}

fn play_card(card: &mut Hda) {
    let mut on: Vec<bool> = Vec::new();
    let mut checked = 0;
    let mut written = 0u64;
    let mut cleared = 0u64;
    let mut playing = false;
    let mut quiet_since = 0;
    let mut block = [[0i16; 2]; 960];
    loop {
        if wireless() {
            card.stop();
            return;
        }
        let now = crate::pic::ticks();
        // ดูว่ามีใครเสียบ/ถอดหูฟังไหม ทุกครึ่งวินาที
        if checked == 0 || now - checked >= 50 {
            checked = now.max(1);
            let jacks = card.jacks();
            let wanted = choose(&jacks, OUTPUT.load(Ordering::Relaxed));
            if wanted != on {
                card.select(&wanted);
                on = wanted.clone();
            }
            let mut m = MIXER.lock();
            m.jacks = jacks;
            m.on = wanted;
        }
        if !playing {
            if MIXER.lock().streams.iter().all(|s| s.paused) {
                tasks::sleep(3);
                continue;
            }
            card.start();
            playing = true;
            PLAYING.store(true, Ordering::Relaxed);
            written = 0;
            cleared = 0;
            quiet_since = now;
        }
        let played = card.position();
        // ล้างส่วนที่เล่นไปแล้ว: ถ้าวันไหนเติมไม่ทัน จะได้ยินความเงียบสั้น ๆ แทนเสียงเก่าวนซ้ำ
        while cleared < played {
            let n = ((played - cleared) as usize).min(SILENCE.len());
            card.put(cleared, &SILENCE[..n]);
            cleared += n as u64;
        }
        if written < played + 96 {
            if written > 0 {
                let late = LATE.fetch_add(1, Ordering::Relaxed) + 1;
                serial_println!("audio: too late {} time(s), by {} frames", late, (played + 96).saturating_sub(written));
            }
            written = played + 480; // ตามไม่ทัน (เครื่องยุ่งมาก): ข้ามไปต่อข้างหน้าแทนการเขียนทับของที่กำลังเล่น
        }
        while written < played + AHEAD {
            let n = ((played + AHEAD - written) as usize).min(block.len());
            if mix(&mut block[..n]) {
                quiet_since = now;
            }
            card.put(written, &block[..n]);
            written += n as u64;
            tasks::ring(tasks::SOUND);
        }
        if now - quiet_since > 100 {
            card.stop(); // เงียบมาหนึ่งวินาที (เสียงที่ค้างในบัฟเฟอร์เล่นหมดแล้ว)
            playing = false;
            PLAYING.store(false, Ordering::Relaxed);
            continue;
        }
        tasks::sleep(2);
    }
}
