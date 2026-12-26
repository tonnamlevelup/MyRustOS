// virgl.rs — สั่งการ์ดจอจริงของเครื่องแม่ให้วาด ผ่าน virtio-gpu (โหมด 3D ชื่อ "virgl")
//
// แนวคิด OS:
// - โหมด 2D ของ virtio-gpu แค่ส่งภาพที่ CPU วาดเสร็จแล้ว โหมด 3D ส่ง "คำสั่งวาด" ไปให้ QEMU
//   แล้ว QEMU สั่งการ์ดจอจริงของเครื่องผ่าน OpenGL อีกต่อ
// - การ์ดจอรู้จักแค่สามเหลี่ยม: สี่เหลี่ยมหนึ่งอัน = สามเหลี่ยมสองอัน จุดมุมทุกจุดพกข้อมูลไปด้วย
//   (ตำแหน่ง, ชี้ตรงไหนของภาพต้นฉบับ, มุมโค้งเท่าไร, จางแค่ไหน)
// - "shader" คือโปรแกรมเล็ก ๆ ที่การ์ดรันกับทุกจุดบนจอพร้อมกันหลายร้อยจุด: รับข้อมูลที่พกมา คืนสีของจุดนั้น
//   มุมโค้งและเงาจึงคำนวณจากสูตรระยะห่างได้เลย ไม่ต้องมีภาพเตรียมไว้
// - ภาพอยู่ในหน่วยความจำของการ์ด (texture) ต้นฉบับอยู่ใน RAM ของเรา แก้แล้วสั่งให้การ์ดดึงเฉพาะส่วนที่เปลี่ยน
// - คำสั่งวาดเรียงเป็นเลข 32 บิต: หัว = (ชนิดคำสั่ง | ชนิดของ << 8 | ยาวกี่คำ << 16) แล้วตามด้วยข้อมูล
// - การผสมสีใช้แบบ "คูณความทึบมาแล้ว" (premultiplied): ผล = สีใหม่ + สีเดิม x (1 - ความทึบ)
//
// ที่มาของเลข: สเปก VIRTIO 1.2 และไฟล์ virgl_protocol.h ของ virglrenderer (MIT) ใช้เป็นข้อมูลอ้างอิง ไม่ได้ก๊อปโค้ด
// shader เขียนเองในภาษา TGSI (ภาษากลางของ Mesa ที่ virgl รับ)

use crate::anim::{cycles, micros, Funnel, Place, View};
use crate::gfx::Rect;
use crate::wobble::Bend;
use crate::virtio_gpu::{self, CONTEXT};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

// คำสั่งของ virtio-gpu
const UNREF: u32 = 0x102;
const ATTACH_BACKING: u32 = 0x106;
const CAPSET_INFO: u32 = 0x108;
const CONTEXT_CREATE: u32 = 0x200;
const CONTEXT_ATTACH: u32 = 0x202;
const CREATE_3D: u32 = 0x204;
const TO_HOST: u32 = 0x205;
const FROM_HOST: u32 = 0x206;
const SUBMIT: u32 = 0x207;

// คำสั่งวาดของ virgl
const CREATE_OBJECT: u32 = 1;
const BIND_OBJECT: u32 = 2;
const DESTROY_OBJECT: u32 = 3;
const SET_VIEWPORT: u32 = 4;
const SET_FRAMEBUFFER: u32 = 5;
const SET_VERTEX_BUFFERS: u32 = 6;
const CLEAR: u32 = 7;
const DRAW: u32 = 8;
const INLINE_WRITE: u32 = 9;
const SET_SAMPLER_VIEWS: u32 = 10;
const BLIT: u32 = 16;
const COPY: u32 = 17;
const BIND_SAMPLER_STATES: u32 = 18;
const BIND_SHADER: u32 = 31;

// ชนิดของ
const BLEND: u32 = 1;
const RASTERIZER: u32 = 2;
const DEPTH: u32 = 3;
const SHADER: u32 = 4;
const VERTEX_ELEMENTS: u32 = 5;
const SAMPLER_VIEW: u32 = 6;
const SAMPLER_STATE: u32 = 7;
const SURFACE: u32 = 8;

const VERTEX: u32 = 0;
const FRAGMENT: u32 = 1;

pub const BGRA: u32 = 1; // 0xAARRGGBB
pub const BGRX: u32 = 2; // 0x00RRGGBB
pub const R8: u32 = 64; // ไบต์เดียวต่อจุด (ความสว่างหรือสีของวิดีโอ)
const FLOAT4: u32 = 31;
const TEXTURE_2D: u32 = 2;
const TARGET: u32 = 1 << 1;
const SOURCE: u32 = 1 << 3;
const VERTEX_BUFFER: u32 = 1 << 4;
const SCANOUT: u32 = 1 << 18;

// เลขของภาพและของในการ์ด: เริ่มสูงไว้ไม่ให้ชนกับภาพของโหมด 2D (virtio_gpu.rs นับจาก 1)
static FLIP: AtomicBool = AtomicBool::new(false); // วาดภาพที่ขึ้นจอต้องกลับหัว
static READ_FLIP: AtomicBool = AtomicBool::new(false); // อ่านภาพที่ขึ้นจอกลับมาได้แถวล่างก่อน
static NEXT: AtomicU32 = AtomicU32::new(0x1000_0000);

fn number() -> u32 {
    NEXT.fetch_add(1, Ordering::Relaxed)
}

type Outcome<T> = Result<T, String>;

// คำสั่งที่ต้องรอคำตอบ (ตอนเริ่มและตอนทดสอบ)
fn ask(kind: u32, words: &[u32], fence: bool) -> Outcome<Vec<u8>> {
    let mut bytes = Vec::with_capacity(24 + words.len() * 4);
    // หัว: ชนิด, flags (1 = ตอบเมื่อการ์ดทำเสร็จจริง ไม่ใช่แค่รับเรื่อง), เลข fence 64 บิต, context, สำรอง
    for w in [kind, fence as u32, 1, 0, CONTEXT, 0].iter().chain(words) {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    let reply = virtio_gpu::request(&bytes, None).ok_or("the card does not answer")?;
    let answer = u32::from_le_bytes([reply[0], reply[1], reply[2], reply[3]]);
    if answer >= 0x1200 {
        return Err(format!("command {:#x} was refused ({:#x})", kind, answer));
    }
    Ok(reply)
}

// ---------- รายการคำสั่งวาด ----------

#[derive(Default)]
pub struct List {
    words: Vec<u32>,
    sent: bool,
}

impl List {
    fn add(&mut self, kind: u32, object: u32, words: &[u32]) {
        self.words.push(kind | object << 8 | (words.len() as u32) << 16);
        self.words.extend_from_slice(words);
    }

    pub fn clear(&mut self) {
        self.words.clear();
        self.sent = false;
    }

    // เฟรมใหม่: ทิ้งเฉพาะที่ส่งไปแล้ว (คำสั่งสร้างภาพที่สั่งไว้ระหว่างเฟรมต้องไม่หาย)
    pub fn recycle(&mut self) {
        if self.sent {
            self.clear();
        }
    }

    // ส่งไปโดยไม่รอ: ห้ามแตะรายการนี้จนกว่า virtio_gpu::begin_frame จะบอกว่าเสร็จ
    pub fn send(&mut self) {
        self.sent = true;
        if !self.words.is_empty() {
            let bytes = self.words.len() as u32 * 4;
            virtio_gpu::post(SUBMIT, &[bytes, 0], Some((self.words.as_ptr() as u64, bytes)));
        }
    }

    // ส่งแล้วรอจนการ์ดทำเสร็จจริง
    fn run(&self) -> Outcome<()> {
        let mut bytes = Vec::new();
        let size = self.words.len() as u32 * 4;
        for w in [SUBMIT, 1, 1, 0, CONTEXT, 0, size, 0] {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        let reply = virtio_gpu::request(&bytes, Some((self.words.as_ptr() as u64, size))).ok_or("the card does not answer")?;
        if reply[1] == 0x12 { Err(String::from("drawing commands were refused")) } else { Ok(()) }
    }

    fn shader(&mut self, handle: u32, stage: u32, text: &str) {
        let mut words = alloc::vec![handle, stage, text.len() as u32 + 1, 1000, 0];
        let mut bytes = Vec::from(text.as_bytes());
        bytes.resize((text.len() + 4) & !3, 0); // ปิดท้ายด้วย 0 และยาวหาร 4 ลงตัว
        words.extend(bytes.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
        self.add(CREATE_OBJECT, SHADER, &words);
    }

    // จากนี้วาดลงภาพนี้
    pub fn target(&mut self, t: &Texture) {
        self.add(SET_FRAMEBUFFER, 0, &[1, 0, t.surface]);
        let (w, h) = (t.width as f32 / 2.0, t.height as f32 / 2.0);
        // OpenGL นับแถวจากล่างขึ้นบน จอนับจากบนลงล่าง: ภาพที่จะขึ้นจออาจต้องวาดกลับหัว (self_test เป็นคนวัด)
        let up = if t.screen && FLIP.load(Ordering::Relaxed) { -h } else { h };
        self.add(SET_VIEWPORT, 0, &[0, w.to_bits(), up.to_bits(), 0.5f32.to_bits(), w.to_bits(), h.to_bits(), 0.5f32.to_bits()]);
    }

    pub fn sources(&mut self, textures: &[&Texture]) {
        let mut words = alloc::vec![FRAGMENT, 0];
        words.extend(textures.iter().map(|t| t.view));
        self.add(SET_SAMPLER_VIEWS, 0, &words);
    }

    pub fn wipe(&mut self, color: [f32; 4]) {
        let [r, g, b, a] = color.map(f32::to_bits);
        self.add(CLEAR, 0, &[1 << 2, r, g, b, a, 0, 0, 0]);
    }
}

// ---------- ภาพในการ์ด ----------

pub struct Texture {
    pub id: u32,
    view: u32,
    surface: u32,
    pub width: usize,
    pub height: usize,
    bytes: usize, // ต่อจุด
    screen: bool, // เอาขึ้นจอได้ (แถวแรกคือบนสุดของจอ)
}

impl Texture {
    // ภาพเปล่าในการ์ด (ไม่รอคำตอบ: สร้างไม่ได้ = นับเป็น error แล้ว compose.rs เลิกใช้โหมดนี้)
    fn make(list: &mut List, format: u32, bind: u32, width: usize, height: usize, flags: u32) -> Texture {
        let t = Texture { id: number(), view: number(), surface: number(), width, height, bytes: if format == R8 { 1 } else { 4 }, screen: flags & 1 != 0 };
        virtio_gpu::post(CREATE_3D, &[t.id, TEXTURE_2D, format, bind, width as u32, height as u32, 1, 1, 0, 0, flags, 0], None);
        virtio_gpu::post(CONTEXT_ATTACH, &[t.id, 0], None);
        if bind & SOURCE != 0 {
            // ช่องสีออกมาตามปกติ (แดง เขียว น้ำเงิน ทึบ) = 0, 1, 2, 3 ช่องละ 3 บิต
            list.add(CREATE_OBJECT, SAMPLER_VIEW, &[t.view, t.id, format, 0, 0, 1 << 3 | 2 << 6 | 3 << 9]);
        }
        if bind & TARGET != 0 {
            list.add(CREATE_OBJECT, SURFACE, &[t.surface, t.id, format, 0, 0]);
        }
        t
    }

    // ภาพที่ต้นฉบับอยู่ใน RAM (memory ต้องอยู่ที่เดิมจนทิ้งภาพนี้)
    pub fn source(list: &mut List, format: u32, width: usize, height: usize, memory: *const u8) -> Texture {
        let t = Texture::make(list, format, SOURCE, width, height, 0);
        let at = memory as u64;
        virtio_gpu::post(ATTACH_BACKING, &[t.id, 1, at as u32, (at >> 32) as u32, (width * height * t.bytes) as u32, 0], None);
        t
    }

    // ภาพที่การ์ดวาดเอง (screen = เอาขึ้นจอได้)
    pub fn target(list: &mut List, width: usize, height: usize, screen: bool) -> Texture {
        let (bind, flags) = if screen { (TARGET | SOURCE | SCANOUT, 1) } else { (TARGET | SOURCE, 0) }; // flag 1 = แถวแรกคือบนสุดของจอ
        Texture::make(list, BGRX, bind, width, height, flags)
    }

    // ส่วน from ของภาพนี้เมื่อใช้เป็นต้นฉบับ (ภาพที่ขึ้นจอเก็บกลับหัวอยู่ในการ์ด)
    pub fn look(&self, [u0, v0, u1, v1]: [f32; 4]) -> [f32; 4] {
        if self.screen && FLIP.load(Ordering::Relaxed) { [u0, 1.0 - v0, u1, 1.0 - v1] } else { [u0, v0, u1, v1] }
    }

    // ให้การ์ดดึงส่วนนี้จากต้นฉบับใน RAM
    pub fn upload(&self, r: Rect) {
        let r = r.intersect(Rect::new(0, 0, self.width as i32, self.height as i32));
        if !r.is_empty() {
            let offset = (r.y as usize * self.width + r.x as usize) * self.bytes;
            virtio_gpu::post(TO_HOST, &[r.x as u32, r.y as u32, 0, r.w as u32, r.h as u32, 1, offset as u32, 0, self.id, 0, (self.width * self.bytes) as u32, 0], None);
        }
    }

    // ทิ้ง (ของใน RAM คืนได้หลัง begin_frame ครั้งหน้า) keep = ให้คนอื่นเป็นคนทิ้งตัวภาพ (ภาพที่ยังอยู่บนจอ)
    pub fn drop_from(self, list: &mut List, keep: bool) {
        list.add(DESTROY_OBJECT, SAMPLER_VIEW, &[self.view]);
        list.add(DESTROY_OBJECT, SURFACE, &[self.surface]);
        if !keep {
            // คำสั่งของการ์ดทำตามลำดับ: ต้องส่งรายการที่ค้าง (ซึ่งอาจยังใช้ภาพนี้) ไปก่อน คนเรียกจึงต้องเรียก send แล้วค่อย free
            FREE.lock().push(self.id);
        }
    }

    // อ่านภาพกลับมาเป็น 0x..RRGGBB (ช้า: ใช้ตอนถ่ายภาพจอและทดสอบ)
    pub fn read(&self, r: Rect) -> Outcome<Vec<u32>> {
        let mut out = alloc::vec![0u32; (r.w * r.h) as usize];
        let flip = self.screen && READ_FLIP.load(Ordering::Relaxed);
        let r = if flip { Rect::new(r.x, self.height as i32 - r.bottom(), r.w, r.h) } else { r };
        let at = out.as_mut_ptr() as u64;
        ask(ATTACH_BACKING, &[self.id, 1, at as u32, (at >> 32) as u32, out.len() as u32 * 4, 0], false)?;
        let got = ask(FROM_HOST, &[r.x as u32, r.y as u32, 0, r.w as u32, r.h as u32, 1, 0, 0, self.id, 0, r.w as u32 * 4, 0], true);
        ask(0x107, &[self.id, 0], false)?; // เลิกผูกก่อนคืน RAM
        if flip {
            let w = r.w as usize;
            for y in 0..r.h as usize / 2 {
                let (top, rest) = out.split_at_mut((r.h as usize - 1 - y) * w);
                top[y * w..(y + 1) * w].swap_with_slice(&mut rest[..w]);
            }
        }
        got.map(|_| out)
    }
}

static FREE: crate::spin::SpinLock<Vec<u32>> = crate::spin::SpinLock::new(Vec::new());

// ทิ้งภาพที่ไม่มีรายการไหนใช้แล้ว (เรียกหลัง send)
pub fn free_textures() {
    let ids = core::mem::take(&mut *FREE.lock());
    for id in ids {
        virtio_gpu::post(UNREF, &[id, 0], None);
    }
}

// ---------- shader ----------

// จุดมุม: ส่งข้อมูลต่อให้ทุกจุดในสามเหลี่ยม (การ์ดเฉลี่ยตามระยะให้เอง)
const CORNERS: &str = "VERT
DCL IN[0]
DCL IN[1]
DCL IN[2]
DCL IN[3]
DCL OUT[0], POSITION
DCL OUT[1], GENERIC[0]
DCL OUT[2], GENERIC[1]
DCL OUT[3], GENERIC[2]
  0: MOV OUT[0], IN[0]
  1: MOV OUT[1], IN[1]
  2: MOV OUT[2], IN[2]
  3: MOV OUT[3], IN[3]
  4: END
";

// PERSPECTIVE = เฉลี่ยโดยคิดความลึก: แผ่นที่เอียงแบบสามมิติภาพจึงไม่บิดเบี้ยว (แผ่นแบน ลึกเท่ากันหมด ผลเหมือน LINEAR)
// ข้อมูลที่จุดภาพได้รับ: IN[0] = (ตำแหน่งในต้นฉบับ u v, ระยะจากกลางกรอบ x y เป็นจุดจอ)
//                      IN[1] = (ครึ่งกว้าง, ครึ่งสูง, รัศมีมุม, ความทึบ)   IN[2] = แล้วแต่ shader
const HEAD: &str = "FRAG
PROPERTY FS_COLOR0_WRITES_ALL_CBUFS 1
DCL IN[0], GENERIC[0], PERSPECTIVE
DCL IN[1], GENERIC[1], PERSPECTIVE
DCL IN[2], GENERIC[2], PERSPECTIVE
DCL OUT[0], COLOR
DCL SAMP[0]
DCL SAMP[1]
DCL SAMP[2]
DCL SVIEW[0], 2D, FLOAT
DCL SVIEW[1], 2D, FLOAT
DCL SVIEW[2], 2D, FLOAT
DCL TEMP[0..7]
IMM[0] FLT32 { 0.5, 0.0, 1.0, 2.0 }
IMM[1] FLT32 { 0.2126, 0.7152, 0.0722, 3.0 }
IMM[2] FLT32 { 0.0627451, 0.5019608, 1.1643836, 0.125 }
IMM[3] FLT32 { 1.45, -0.45, 4.0, 0.0833333 }
IMM[4] FLT32 { 10.0, 0.25, 0.375, 0.0 }
";

// TEMP[1].x = ระยะจากขอบของสี่เหลี่ยมมุมโค้ง (ลบ = ข้างใน): q = |p| - ครึ่ง + r,  d = |max(q, 0)| + min(max(q.x, q.y), 0) - r
const DISTANCE: &str = "MOV TEMP[0].xy, IN[0].zwww
";
const DISTANCE_REST: &str = "ADD TEMP[0].xy, |TEMP[0].xyyy|, -IN[1].xyyy
ADD TEMP[0].xy, TEMP[0].xyyy, IN[1].zzzz
MAX TEMP[2].xy, TEMP[0].xyyy, IMM[0].yyyy
DP2 TEMP[2].x, TEMP[2].xyyy, TEMP[2].xyyy
SQRT TEMP[2].x, TEMP[2].xxxx
MAX TEMP[3].x, TEMP[0].xxxx, TEMP[0].yyyy
MIN TEMP[3].x, TEMP[3].xxxx, IMM[0].yyyy
ADD TEMP[1].x, TEMP[2].xxxx, TEMP[3].xxxx
ADD TEMP[1].x, TEMP[1].xxxx, -IN[1].zzzz
";
// TEMP[1].x = จุดนี้อยู่ในกรอบกี่ส่วน (ขอบโค้งเรียบ) x ความทึบ
const COVER: &str = "ADD_SAT TEMP[1].x, IMM[0].xxxx, -TEMP[1].xxxx
MUL TEMP[1].x, TEMP[1].xxxx, IN[1].wwww
";
// สีใน TEMP[4].xyz (ทึบ) ออกไปตาม TEMP[1].x
const FINISH: &str = "MUL TEMP[4].xyz, TEMP[4].xyzz, TEMP[1].xxxx
MOV TEMP[4].w, TEMP[1].xxxx
MOV OUT[0], TEMP[4]
END
";

// หน้าต่าง: ภาพทึบ มุมโค้ง
const WINDOW: &[&str] = &[DISTANCE, DISTANCE_REST, COVER, "TEX TEMP[4], IN[0].xyyy, SAMP[0], 2D\n", FINISH];
// แผ่นใสที่คูณความทึบมาแล้ว
const SHEET: &[&str] = &["TEX TEMP[4], IN[0].xyyy, SAMP[0], 2D\nMUL TEMP[4], TEMP[4], IN[1].wwww\nMOV OUT[0], TEMP[4]\nEND\n"];
// สีล้วน มุมโค้ง (IN[2] = สีที่ยังไม่คูณ)
const FLAT: &[&str] = &[DISTANCE, DISTANCE_REST, COVER, "MOV TEMP[4], IN[2]\n", FINISH];
// กระจก: ภาพเบลอที่เร่งสีให้สดขึ้น (แบบ macOS) มุมโค้ง
const GLASS: &[&str] = &[
    DISTANCE,
    DISTANCE_REST,
    COVER,
    "TEX TEMP[4], IN[0].xyyy, SAMP[0], 2D
DP3 TEMP[5].x, TEMP[4].xyzz, IMM[1].xyzz
MUL TEMP[5].x, TEMP[5].xxxx, IMM[3].yyyy
MAD_SAT TEMP[4].xyz, TEMP[4].xyzz, IMM[3].xxxx, TEMP[5].xxxx
",
    FINISH,
];
// เงา: IN[2] = (ฟุ้งกี่จุด, เลื่อนลงกี่จุด) ใต้ตัวกรอบเองไม่มีเงา (แผ่นใสจะได้ไม่หม่น)
const SHADOW: &[&str] = &[
    DISTANCE,
    DISTANCE_REST,
    "ADD_SAT TEMP[6].x, TEMP[1].xxxx, IMM[0].xxxx
MOV TEMP[0].x, IN[0].zzzz
ADD TEMP[0].y, IN[0].wwww, -IN[2].yyyy
",
    DISTANCE_REST,
    "RCP TEMP[5].x, IN[2].xxxx
MUL TEMP[5].x, TEMP[5].xxxx, TEMP[1].xxxx
MAD_SAT TEMP[5].x, TEMP[5].xxxx, -IMM[0].xxxx, IMM[0].xxxx
MUL TEMP[7].x, TEMP[5].xxxx, TEMP[5].xxxx
MAD TEMP[5].x, TEMP[5].xxxx, -IMM[0].wwww, IMM[1].wwww
MUL TEMP[5].x, TEMP[5].xxxx, TEMP[7].xxxx
MUL TEMP[5].x, TEMP[5].xxxx, TEMP[6].xxxx
MUL TEMP[5].x, TEMP[5].xxxx, IN[1].wwww
MOV TEMP[4], IMM[0].yyyy
MOV TEMP[4].w, TEMP[5].xxxx
MOV OUT[0], TEMP[4]
END
",
];
// เบลอแบบย่อแล้วขยาย (dual Kawase): IN[2].xy = ครึ่งจุดของภาพต้นทาง แต่ละครั้งอ่านไม่กี่จุดแต่รวมแล้วฟุ้งกว้าง
const SMALLER: &[&str] = &["TEX TEMP[0], IN[0].xyyy, SAMP[0], 2D
MUL TEMP[0], TEMP[0], IMM[3].zzzz
ADD TEMP[1].xy, IN[0].xyyy, IN[2].xyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
ADD TEMP[0], TEMP[0], TEMP[2]
ADD TEMP[1].xy, IN[0].xyyy, -IN[2].xyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
ADD TEMP[0], TEMP[0], TEMP[2]
ADD TEMP[1].x, IN[0].xxxx, IN[2].xxxx
ADD TEMP[1].y, IN[0].yyyy, -IN[2].yyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
ADD TEMP[0], TEMP[0], TEMP[2]
ADD TEMP[1].x, IN[0].xxxx, -IN[2].xxxx
ADD TEMP[1].y, IN[0].yyyy, IN[2].yyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
ADD TEMP[0], TEMP[0], TEMP[2]
MUL TEMP[0], TEMP[0], IMM[2].wwww
MOV TEMP[0].w, IMM[0].zzzz
MOV OUT[0], TEMP[0]
END
"];
const BIGGER: &[&str] = &["MUL TEMP[7].xy, IN[2].xyyy, IMM[0].wwww
ADD TEMP[1].x, IN[0].xxxx, -TEMP[7].xxxx
MOV TEMP[1].y, IN[0].yyyy
TEX TEMP[0], TEMP[1].xyyy, SAMP[0], 2D
ADD TEMP[1].x, IN[0].xxxx, TEMP[7].xxxx
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
ADD TEMP[0], TEMP[0], TEMP[2]
MOV TEMP[1].x, IN[0].xxxx
ADD TEMP[1].y, IN[0].yyyy, TEMP[7].yyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
ADD TEMP[0], TEMP[0], TEMP[2]
ADD TEMP[1].y, IN[0].yyyy, -TEMP[7].yyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
ADD TEMP[0], TEMP[0], TEMP[2]
ADD TEMP[1].xy, IN[0].xyyy, IN[2].xyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].wwww, TEMP[0]
ADD TEMP[1].xy, IN[0].xyyy, -IN[2].xyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].wwww, TEMP[0]
ADD TEMP[1].x, IN[0].xxxx, IN[2].xxxx
ADD TEMP[1].y, IN[0].yyyy, -IN[2].yyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].wwww, TEMP[0]
ADD TEMP[1].x, IN[0].xxxx, -IN[2].xxxx
ADD TEMP[1].y, IN[0].yyyy, IN[2].yyyy
TEX TEMP[2], TEMP[1].xyyy, SAMP[0], 2D
MAD TEMP[0], TEMP[2], IMM[0].wwww, TEMP[0]
MUL TEMP[0], TEMP[0], IMM[3].wwww
MOV TEMP[0].w, IMM[0].zzzz
MOV OUT[0], TEMP[0]
END
"];
// วิดีโอ: ภาพสามแผ่น (สว่าง, น้ำเงิน, แดง) → RGB  IN[2] = (แดงจาก v, เขียวจาก u, เขียวจาก v, น้ำเงินจาก u)
const VIDEO: &[&str] = &["TEX TEMP[0].x, IN[0].xyyy, SAMP[0], 2D
TEX TEMP[1].x, IN[0].xyyy, SAMP[1], 2D
TEX TEMP[2].x, IN[0].xyyy, SAMP[2], 2D
ADD TEMP[0].x, TEMP[0].xxxx, -IMM[2].xxxx
MUL TEMP[0].x, TEMP[0].xxxx, IMM[2].zzzz
ADD TEMP[1].x, TEMP[1].xxxx, -IMM[2].yyyy
ADD TEMP[2].x, TEMP[2].xxxx, -IMM[2].yyyy
MAD TEMP[4].x, TEMP[2].xxxx, IN[2].xxxx, TEMP[0].xxxx
MAD TEMP[4].y, TEMP[1].xxxx, -IN[2].yyyy, TEMP[0].xxxx
MAD TEMP[4].y, TEMP[2].xxxx, -IN[2].zzzz, TEMP[4].yyyy
MAD TEMP[4].z, TEMP[1].xxxx, IN[2].wwww, TEMP[0].xxxx
MOV_SAT TEMP[4].xyz, TEMP[4].xyzz
", DISTANCE, DISTANCE_REST, COVER, FINISH];

// หน้าต่างที่ถูกดูดลงไอคอน (anim::Funnel): แต่ละแถวของจอคิดเองว่าเนื้อเริ่มที่ไหน กว้างเท่าไร
// IN[0] = (x ของจอ, แถวของต้นฉบับ 0-1, -, ห่างจากจุดที่โค้งเริ่มกี่แถว)
// IN[1] = (-, ความสูงของเนื้อ, 1 / ความยาวของโค้ง, ความทึบ)   IN[2] = (ซ้าย, กว้าง, ที่ก้นซ้ายเปลี่ยนไป, กว้างเปลี่ยนไป)
const FUNNEL: &[&str] = &["MUL_SAT TEMP[0].x, IN[0].wwww, IN[1].zzzz
ADD TEMP[0].y, IMM[1].wwww, -TEMP[0].xxxx
ADD TEMP[0].y, TEMP[0].yyyy, -TEMP[0].xxxx
MUL TEMP[0].x, TEMP[0].xxxx, TEMP[0].xxxx
MUL TEMP[0].x, TEMP[0].xxxx, TEMP[0].yyyy
MAD TEMP[0].z, TEMP[0].xxxx, IN[2].zzzz, IN[2].xxxx
MAD TEMP[0].w, TEMP[0].xxxx, IN[2].wwww, IN[2].yyyy
ADD TEMP[6].x, IN[0].xxxx, -TEMP[0].zzzz
ADD TEMP[6].y, TEMP[0].wwww, -TEMP[6].xxxx
MIN TEMP[6].y, TEMP[6].yyyy, TEMP[6].xxxx
RCP TEMP[6].z, TEMP[0].wwww
MUL TEMP[5].x, TEMP[6].xxxx, TEMP[6].zzzz
MOV TEMP[5].y, IN[0].yyyy
ADD TEMP[0].xy, TEMP[5].xyyy, -IMM[0].xxxx
MUL TEMP[0].x, TEMP[0].xxxx, IN[2].yyyy
MUL TEMP[0].y, TEMP[0].yyyy, IN[1].yyyy
MUL TEMP[7].x, IN[2].yyyy, IMM[0].xxxx
MUL TEMP[7].y, IN[1].yyyy, IMM[0].xxxx
ADD TEMP[0].xy, |TEMP[0].xyyy|, -TEMP[7].xyyy
ADD TEMP[0].xy, TEMP[0].xyyy, IMM[4].xxxx
MAX TEMP[0].xy, TEMP[0].xyyy, IMM[0].yyyy
DP2 TEMP[2].x, TEMP[0].xyyy, TEMP[0].xyyy
SQRT TEMP[2].x, TEMP[2].xxxx
ADD TEMP[2].x, IMM[4].xxxx, -TEMP[2].xxxx
MIN TEMP[6].y, TEMP[6].yyyy, TEMP[2].xxxx
ADD_SAT TEMP[1].x, TEMP[6].yyyy, IMM[0].xxxx
MUL TEMP[1].x, TEMP[1].xxxx, IN[1].wwww
",
// คอขวดย่อภาพลงหลายสิบเท่า: อ่านสี่จุดในหนึ่งจุดจอแล้วเฉลี่ย ไม่งั้นระยิบระยับ
"MAD TEMP[5].x, TEMP[6].zzzz, -IMM[4].zzzz, TEMP[5].xxxx
MUL TEMP[6].z, TEMP[6].zzzz, IMM[4].yyyy
TEX TEMP[4], TEMP[5].xyyy, SAMP[0], 2D
ADD TEMP[5].x, TEMP[5].xxxx, TEMP[6].zzzz
TEX TEMP[3], TEMP[5].xyyy, SAMP[0], 2D
ADD TEMP[4].xyz, TEMP[4].xyzz, TEMP[3].xyzz
ADD TEMP[5].x, TEMP[5].xxxx, TEMP[6].zzzz
TEX TEMP[3], TEMP[5].xyyy, SAMP[0], 2D
ADD TEMP[4].xyz, TEMP[4].xyzz, TEMP[3].xyzz
ADD TEMP[5].x, TEMP[5].xxxx, TEMP[6].zzzz
TEX TEMP[3], TEMP[5].xyyy, SAMP[0], 2D
ADD TEMP[4].xyz, TEMP[4].xyzz, TEMP[3].xyzz
MUL TEMP[4].xyz, TEMP[4].xyzz, IMM[4].yyyy
", FINISH];

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Look {
    Window,
    Sheet,
    Flat,
    Glass,
    Shadow,
    Smaller,
    Bigger,
    Video,
    Funnel,
}

const LOOKS: [(Look, &[&str]); 9] = [
    (Look::Window, WINDOW),
    (Look::Sheet, SHEET),
    (Look::Flat, FLAT),
    (Look::Glass, GLASS),
    (Look::Shadow, SHADOW),
    (Look::Smaller, SMALLER),
    (Look::Bigger, BIGGER),
    (Look::Video, VIDEO),
    (Look::Funnel, FUNNEL),
];

// ---------- ปากกา: วาดสี่เหลี่ยมด้วย shader ----------

// สี่เหลี่ยมหนึ่งอันที่จะวาด
#[derive(Clone, Copy)]
pub struct Quad {
    pub area: Rect,      // วาดตรงไหนของภาพปลายทาง
    pub from: [f32; 4],  // ส่วนไหนของต้นฉบับ (u0, v0, u1, v1) 0-1
    pub shape: Rect,     // กรอบที่ใช้คิดมุมโค้ง (ปกติ = area; เงาใหญ่กว่ากรอบ)
    pub radius: f32,
    pub alpha: f32,
    pub extra: [f32; 4],
    pub warp: Warp, // area ยังเป็นพิกัดตอนแบนเสมอ
}

// สี่เหลี่ยมนี้ถูกบิดยังไงก่อนขึ้นจอ
#[derive(Clone, Copy)]
pub enum Warp {
    None,
    View(View), // มองเอียงแบบสามมิติ (anim.rs)
    Bend(Bend), // ผิวโค้ง (wobble.rs): ต้องแบ่งเป็นช่องเล็ก ๆ เพราะการ์ดรู้จักแค่สามเหลี่ยมแบน
}

impl Quad {
    pub fn new(area: Rect) -> Quad {
        Quad { area, from: [0.0, 0.0, 1.0, 1.0], shape: area, radius: 0.0, alpha: 1.0, extra: [0.0; 4], warp: Warp::None }
    }

    // ใช้กับ Look::Funnel
    pub fn funnel(f: &Funnel, alpha: f32) -> Quad {
        let area = Place::Funnel(*f).bounds();
        let v = |y: i32| (y as f32 - f.top) / f.span;
        let (y0, span) = (f.y0 as i32, f.span as i32); // y0 เป็นจำนวนเต็มอยู่แล้ว (ขอบบนของหน้าต่าง)
        Quad {
            area,
            from: [area.x as f32, v(area.y), area.right() as f32, v(area.bottom())],
            shape: Rect::new(area.x, y0 - span, 2, 2 * span),
            radius: 1.0 / (f.y1 - f.y0),
            alpha,
            extra: [f.left, f.width, f.pull.0, f.pull.1],
            warp: Warp::None,
        }
    }
}

const FLOATS: usize = 16; // ต่อจุดมุม
const MOST_QUADS: usize = 1536; // หน้าต่างที่โค้งหนึ่งบาน + เงาใช้ได้ถึง 384

pub struct Pen {
    shaders: [u32; 9],
    buffer: u32,
    used: usize, // จุดมุมที่ใช้ไปแล้วในเฟรมนี้
    now: Option<Look>,
}

impl Pen {
    // สร้างของทุกอย่างที่ต้องใช้วาดไว้ในการ์ดครั้งเดียว
    pub fn new(list: &mut List) -> Pen {
        let buffer = number();
        virtio_gpu::post(CREATE_3D, &[buffer, 0, R8, VERTEX_BUFFER, (MOST_QUADS * 6 * FLOATS * 4) as u32, 1, 1, 1, 0, 0, 0, 0], None);
        virtio_gpu::post(CONTEXT_ATTACH, &[buffer, 0], None);

        let vertex = number();
        list.shader(vertex, VERTEX, CORNERS);
        let shaders = LOOKS.map(|(_, parts)| {
            let handle = number();
            let mut text = String::from(HEAD);
            parts.iter().for_each(|p| text.push_str(p));
            list.shader(handle, FRAGMENT, &text);
            handle
        });

        // ผล = สีใหม่ x 1 + สีเดิม x (1 - ความทึบของสีใหม่)
        let (one, rest) = (1u32, 0x13u32);
        let state = 1 | one << 4 | rest << 9 | one << 17 | rest << 22 | 0xF << 27;
        let blend = number();
        list.add(CREATE_OBJECT, BLEND, &[blend, 0, 0, state, 0, 0, 0, 0, 0, 0, 0]);
        let raster = number();
        // ไม่ตัดด้านหลัง, จุดกึ่งกลางพิกเซลอยู่ที่ .5, นับขอบล่างแบบ OpenGL
        list.add(CREATE_OBJECT, RASTERIZER, &[raster, 1 << 1 | 1 << 15 | 1 << 29 | 1 << 30, 1f32.to_bits(), 0, 0, 1f32.to_bits(), 0, 0, 0]);
        let depth = number();
        list.add(CREATE_OBJECT, DEPTH, &[depth, 0, 0, 0, 0]);
        let sampler = number();
        // เฉลี่ยจุดข้าง ๆ ตอนย่อขยาย และเลยขอบภาพ = ใช้จุดขอบ
        let clamp = 2 | 2 << 3 | 2 << 6 | 1 << 9 | 2 << 11 | 1 << 13;
        list.add(CREATE_OBJECT, SAMPLER_STATE, &[sampler, clamp, 0, 0, 0, 0, 0, 0, 0]);
        let elements = number();
        let mut layout = alloc::vec![elements];
        for i in 0..4 {
            layout.extend([i * 16, 0, 0, FLOAT4]);
        }
        list.add(CREATE_OBJECT, VERTEX_ELEMENTS, &layout);

        for (kind, handle) in [(BLEND, blend), (RASTERIZER, raster), (DEPTH, depth), (VERTEX_ELEMENTS, elements)] {
            list.add(BIND_OBJECT, kind, &[handle]);
        }
        list.add(BIND_SAMPLER_STATES, 0, &[FRAGMENT, 0, sampler, sampler, sampler]);
        list.add(BIND_SHADER, 0, &[vertex, VERTEX]);
        list.add(SET_VERTEX_BUFFERS, 0, &[(FLOATS * 4) as u32, 0, buffer]);
        Pen { shaders, buffer, used: 0, now: None }
    }

    pub fn begin(&mut self) {
        self.used = 0;
    }

    // วาดสี่เหลี่ยมเหล่านี้ด้วย shader เดียวกันและภาพต้นฉบับที่ตั้งไว้ ลงภาพปลายทางขนาด size
    pub fn draw(&mut self, list: &mut List, look: Look, size: (usize, usize), quads: &[Quad]) {
        let mut room = MOST_QUADS - self.used / 6;
        if quads.is_empty() || room == 0 {
            return;
        }
        if self.now != Some(look) {
            self.now = Some(look);
            list.add(BIND_SHADER, 0, &[self.shaders[look as usize], FRAGMENT]);
        }
        let mut data = Vec::with_capacity(quads.len() * 6 * FLOATS);
        for q in quads {
            let (x0, y0, x1, y1) = (q.area.x as f32, q.area.y as f32, q.area.right() as f32, q.area.bottom() as f32);
            let (hw, hh) = (q.shape.w as f32 / 2.0, q.shape.h as f32 / 2.0);
            let (cx, cy) = (q.shape.x as f32 + hw, q.shape.y as f32 + hh);
            let [u0, v0, u1, v1] = q.from;
            let (across, down) = if let Warp::Bend(_) = q.warp { Bend::cells(q.area) } else { (1, 1) };
            for cell in 0..across * down {
                if room == 0 {
                    break;
                }
                room -= 1;
                let (i, j) = (cell % across, cell / across);
                for (i, j) in [(i, j), (i + 1, j), (i, j + 1), (i, j + 1), (i + 1, j), (i + 1, j + 1)] {
                    let (a, b) = (i as f32 / across as f32, j as f32 / down as f32);
                    let (x, y, u, v) = (x0 + (x1 - x0) * a, y0 + (y1 - y0) * b, u0 + (u1 - u0) * a, v0 + (v1 - v0) * b);
                    // การ์ดหาร x y ด้วยค่าที่สี่ (ความลึก) ให้เอง
                    let (sx, sy, depth) = match &q.warp {
                        Warp::None => (x, y, 1.0),
                        Warp::View(view) => view.project(x, y),
                        Warp::Bend(bend) => {
                            let p = bend.at(x, y);
                            (p.0, p.1, 1.0)
                        }
                    };
                    data.extend([(sx * 2.0 / size.0 as f32 - 1.0) * depth, (sy * 2.0 / size.1 as f32 - 1.0) * depth, 0.0, depth, u, v, x - cx, y - cy, hw, hh, q.radius, q.alpha].map(f32::to_bits));
                    data.extend(q.extra.map(f32::to_bits));
                }
            }
        }
        let count = data.len() / FLOATS;
        // เขียนจุดมุมลงบัฟเฟอร์ของการ์ดในรายการเดียวกับคำสั่งวาด (ที่ใหม่ทุกครั้งในเฟรม ไม่ทับของที่ยังไม่ได้วาด)
        let at = (self.used * FLOATS * 4) as u32;
        list.words.push(INLINE_WRITE | (11 + data.len() as u32) << 16);
        list.words.extend([self.buffer, 0, 0, 0, 0, at, 0, 0, data.len() as u32 * 4, 1, 1]);
        list.words.extend_from_slice(&data);
        list.add(DRAW, 0, &[self.used as u32, count as u32, 4, 0, 1, 0, 0, 0, 0, 0, u32::MAX, 0]);
        self.used += count;
    }
}

// เปิด context 3D (ครั้งเดียวต่อการเปิดการ์ด)
pub fn open() -> Outcome<()> {
    let mut name = [0u32; 18];
    name[0] = 4;
    name[2] = u32::from_le_bytes(*b"myos");
    ask(CONTEXT_CREATE, &name, false).map(|_| ())
}

// วาดฉากเล็กที่รู้คำตอบแล้วอ่านกลับมาตรวจ: QEMU ไม่บอกเราเมื่อ shader ผิด จึงต้องดูที่ภาพ
// (ใช้ได้จริงเท่านั้นจึงให้การ์ดวาด desktop)
pub fn self_test(pen: &mut Pen, list: &mut List) -> Outcome<()> {
    let picture = [0x0000_00FFu32, 0x0000_FF00, 0x00FF_0000, 0x00FF_FFFF]; // น้ำเงิน เขียว / แดง ขาว
    let glass = [0x8080_0000u32; 4]; // แดงครึ่งใส (คูณมาแล้ว)
    let gray = [[128u8; 4], [90; 4], [240; 4]];
    let source = Texture::source(list, BGRX, 2, 2, picture.as_ptr() as *const u8);
    let sheet = Texture::source(list, BGRA, 2, 2, glass.as_ptr() as *const u8);
    let planes = [0, 1, 2].map(|i| Texture::source(list, R8, 2, 2, gray[i].as_ptr()));
    let whole = Rect::new(0, 0, 2, 2);
    source.upload(whole);
    sheet.upload(whole);
    planes.iter().for_each(|p| p.upload(whole));
    let target = Texture::target(list, 64, 64, false);
    let small = Texture::target(list, 32, 32, false);
    let size = (64, 64);
    pen.begin();
    list.target(&target);
    list.wipe([0.0, 0.0, 1.0, 1.0]);
    // หน้าต่าง 32 x 32 มุมโค้ง 8 ที่มุมซ้ายบน ใช้แค่จุดซ้ายล่างของภาพ (แดง)
    list.sources(&[&source]);
    let mut q = Quad::new(Rect::new(0, 0, 32, 32));
    (q.from, q.radius) = ([0.0, 0.75, 0.25, 1.0], 8.0);
    pen.draw(list, Look::Window, size, &[q]);
    // แผ่นใสทับครึ่งขวาบน
    list.sources(&[&sheet]);
    pen.draw(list, Look::Sheet, size, &[Quad::new(Rect::new(32, 0, 32, 32))]);
    // เงาของกรอบ 16 x 16 ในช่องซ้ายล่าง
    let mut q = Quad::new(Rect::new(0, 32, 32, 32));
    (q.shape, q.alpha, q.extra) = (Rect::new(8, 40, 16, 16), 1.0, [8.0, 0.0, 0.0, 0.0]);
    pen.draw(list, Look::Shadow, size, &[q]);
    // วิดีโอช่องขวาล่าง
    list.sources(&[&planes[0], &planes[1], &planes[2]]);
    let mut q = Quad::new(Rect::new(32, 32, 32, 32));
    q.extra = [1.793, 0.213, 0.533, 2.112];
    pen.draw(list, Look::Video, size, &[q]);
    // ย่อ แล้วขยายกลับ แล้ววางเป็นกระจก: ใช้ตรวจว่า shader คอมไพล์ผ่าน
    list.sources(&[&target]);
    list.target(&small);
    let mut q = Quad::new(Rect::new(0, 0, 32, 32));
    q.extra = [0.5 / 64.0, 0.5 / 64.0, 0.0, 0.0];
    pen.draw(list, Look::Smaller, (32, 32), &[q]);
    let big = Texture::target(list, 64, 64, false);
    list.target(&big);
    list.sources(&[&small]);
    let mut q = Quad::new(Rect::new(0, 0, 64, 32));
    (q.from, q.extra) = ([0.0, 0.0, 1.0, 0.5], [0.5 / 32.0, 0.5 / 32.0, 0.0, 0.0]);
    pen.draw(list, Look::Bigger, size, &[q]);
    let mut q = Quad::new(Rect::new(0, 32, 32, 32));
    q.from = [0.0, 0.0, 0.5, 0.5];
    pen.draw(list, Look::Glass, size, &[q]);
    let mut q = Quad::new(Rect::new(32, 32, 32, 32));
    q.extra = [1.0, 0.5, 0.0, 1.0];
    pen.draw(list, Look::Flat, size, &[q]);
    // หน้าต่างที่ถูกดูดลงไอคอน และแผ่นที่มองเอียง (แอนิเมชันเปิด/ปิด)
    let (funnel, tilted) = (Texture::target(list, 64, 64, false), Texture::target(list, 64, 64, false));
    list.sources(&[&source]);
    list.target(&funnel);
    list.wipe([0.0, 0.0, 0.0, 1.0]);
    let scene = Rect::new(0, 0, 64, 64);
    pen.draw(list, Look::Funnel, size, &[Quad::funnel(&Funnel::new(scene, Rect::new(24, 56, 16, 16), 1.0, 0.0), 1.0)]);
    list.target(&tilted);
    list.wipe([0.0, 0.0, 0.0, 1.0]);
    let mut q = Quad::new(scene);
    q.warp = Warp::View(View { rect: scene, scale: 0.5, lean: 0.4 });
    pen.draw(list, Look::Window, size, &[q]);
    list.run()?;
    list.clear();

    let near = |got: u32, want: u32, off: u32| [0, 8, 16].iter().all(|s| (got >> s & 255).abs_diff(want >> s & 255) <= off);
    let check = |t: &Texture, name: &str, points: &[(i32, i32, u32, u32)]| -> Outcome<()> {
        let got = t.read(Rect::new(0, 0, 64, 64))?;
        for &(x, y, want, off) in points {
            let p = got[(y * 64 + x) as usize] & 0xFF_FFFF;
            if !near(p, want, off) {
                return Err(format!("{}: point {},{} is {:06x}, not {:06x}", name, x, y, p, want));
            }
        }
        Ok(())
    };
    let first = check(&target, "scene", &[
        (16, 16, 0xFF0000, 1), // หน้าต่าง
        (0, 0, 0x0000FF, 1),   // มุมที่โค้งหายไป เห็นพื้น
        (1, 16, 0xFF0000, 1),  // ขอบตรงต้องเต็ม
        (48, 16, 0x80007F, 2), // แดงครึ่งใสบนน้ำเงิน
        (16, 48, 0x0000FF, 1), // ใต้ตัวกรอบไม่มีเงา
        (16, 38, 0x0000A3, 2), // ห่างขอบ 1.5 จุด: t = 0.5 - 1.5/16, เงา = t²(3 - 2t) = 36%
        (48, 48, 0xFF4F32, 3), // วิดีโอ
    ]);
    let second = check(&big, "blur", &[(16, 16, 0xFF0000, 12), (48, 16, 0x80007F, 12), (16, 48, 0xFF0000, 24), (48, 48, 0xFF8000, 2)]);
    let third = check(&funnel, "funnel", &[
        (32, 8, 0x008080, 14),  // กลางขอบบน: ครึ่งน้ำเงินครึ่งเขียว
        (1, 1, 0x000000, 1),    // มุมโค้ง
        (8, 32, 0x000000, 1),   // ครึ่งทางลงมา ขอบซ้ายอยู่ที่ x = 13.5
        (32, 60, 0xFF9595, 14), // คอขวดยังเห็นทั้งความกว้างของภาพ: ค่อนไปทางขวา 58%
    ]);
    let fourth = check(&tilted, "tilt", &[
        (16, 16, 0x0000FF, 2),  // ด้านซ้ายใกล้ตา จึงสูงกว่า
        (43, 15, 0x000000, 1),  // ด้านขวาไกลตา เตี้ยกว่า
        (31, 45, 0xFF7777, 18), // กลางภาพอยู่ค่อนไปทางขวาของรูป (ไม่คิดความลึก = ได้สีที่อ่อนกว่านี้มาก)
    ]);
    for t in [source, sheet, target, small, big, funnel, tilted].into_iter().chain(planes) {
        t.drop_from(list, false);
    }
    list.run()?;
    list.clear();
    free_textures();
    virtio_gpu::finish();
    first.and(second).and(third).and(fourth)?;
    find_top(pen, list)
}

// ด้านไหนของภาพคือบนของจอ: ภาพที่ส่งขึ้นไปจาก RAM แถวแรกอยู่บนแน่นอน (สเปกของ virtio-gpu)
// วาดภาพเดียวกันด้วยการ์ดแล้วอ่านกลับมา ต้องออกมาเหมือนกัน ไม่เหมือน = ต้องวาดกลับหัว
fn find_top(pen: &mut Pen, list: &mut List) -> Outcome<()> {
    const TOP: u32 = 0xFF0000;
    let pattern: Vec<u32> = (0..64 * 64).map(|i| if i < 64 * 32 { TOP } else { 0xFF }).collect();
    let all = Rect::new(0, 0, 64, 64);
    let source = Texture::source(list, BGRX, 64, 64, pattern.as_ptr() as *const u8);
    source.upload(all);
    let sent = Texture::make(list, BGRX, TARGET | SOURCE | SCANOUT, 64, 64, 1);
    let at = pattern.as_ptr() as u64;
    ask(ATTACH_BACKING, &[sent.id, 1, at as u32, (at >> 32) as u32, 64 * 64 * 4, 0], false)?;
    sent.upload(all);
    virtio_gpu::finish();
    ask(0x107, &[sent.id, 0], false)?;
    let drawn = Texture::target(list, 64, 64, true);
    let copy = Texture::target(list, 64, 64, false);
    let top = |t: &Texture| t.read(all).map(|p| p[64 * 8 + 32] & 0xFF_FFFF == TOP);
    READ_FLIP.store(false, Ordering::Relaxed);
    READ_FLIP.store(!top(&sent)?, Ordering::Relaxed);
    let mut paint = |list: &mut List| -> Outcome<(bool, bool)> {
        pen.begin();
        list.target(&drawn);
        list.sources(&[&source]);
        pen.draw(list, Look::Sheet, (64, 64), &[Quad::new(all)]);
        // แล้วใช้มันเป็นต้นฉบับอีกที (แบบที่เบลอทำ)
        list.target(&copy);
        list.sources(&[&drawn]);
        let mut q = Quad::new(all);
        q.from = drawn.look(q.from);
        pen.draw(list, Look::Sheet, (64, 64), &[q]);
        list.run()?;
        list.clear();
        Ok((top(&drawn)?, top(&copy)?))
    };
    FLIP.store(false, Ordering::Relaxed);
    let mut right = paint(list)?;
    if !right.0 {
        FLIP.store(true, Ordering::Relaxed);
        right = paint(list)?;
    }
    for t in [source, sent, drawn, copy] {
        t.drop_from(list, false);
    }
    list.run()?;
    list.clear();
    free_textures();
    virtio_gpu::finish();
    serial_println!("compose: the top row is {} when drawing, {} when reading", if FLIP.load(Ordering::Relaxed) { "last" } else { "first" }, if READ_FLIP.load(Ordering::Relaxed) { "last" } else { "first" });
    if right == (true, true) { Ok(()) } else { Err(format!("the picture is upside down {:?}", right)) }
}

// การ์ดยังรับคำสั่งวาดอยู่ไหม: ระบายสีที่ไม่ซ้ำกับครั้งก่อนลงภาพเล็ก แล้วอ่านกลับมาดูหนึ่งจุด
// (คำสั่งที่ผิดครั้งเดียวทำให้ QEMU เลิกทำทุกคำสั่งหลังจากนั้น โดยตอบเราว่า "สำเร็จ" ตามปกติ)
pub fn healthy(pen: &mut Pen, list: &mut List) -> bool {
    static ROUND: AtomicU32 = AtomicU32::new(1);
    let shade = ROUND.fetch_add(1, Ordering::Relaxed) % 200 + 20;
    let t = Texture::target(list, 4, 4, false);
    let all = Rect::new(0, 0, 4, 4);
    let mut q = Quad::new(all);
    q.extra = [shade as f32 / 255.0, 0.0, 1.0, 1.0];
    pen.begin();
    list.target(&t);
    pen.draw(list, Look::Flat, (4, 4), &[q]);
    let good = list.run().is_ok() && t.read(Rect::new(1, 1, 1, 1)).is_ok_and(|p| (p[0] >> 16 & 255).abs_diff(shade) <= 1 && p[0] & 255 == 255);
    list.clear();
    t.drop_from(list, false);
    list.run().is_ok() && { list.clear(); free_textures(); good }
}

// ---------- คำสั่ง "gpu test": วัดความเร็ว ----------

pub fn test() -> String {
    let mut out = String::new();
    match measure(&mut out) {
        Ok(()) => out.push_str("The graphics card of this computer works for the OS."),
        Err(why) => out.push_str(&format!("FAILED: {}", why)),
    }
    serial_println!("{}", out);
    out
}

fn measure(out: &mut String) -> Outcome<()> {
    if !virtio_gpu::has_3d() {
        return Err(String::from("this card has no 3D mode (QEMU: -device virtio-vga-gl -display sdl,gl=on)"));
    }
    let info = ask(CAPSET_INFO, &[0, 0], false)?;
    out.push_str(&format!("3D protocol {}, version {}\n", info[24], info[28]));
    if !crate::compose::opened() {
        open()?;
    }
    const W: usize = 1920;
    const H: usize = 1080;
    let mut list = List::default();
    let (a, b) = (Texture::target(&mut list, W, H, false), Texture::target(&mut list, W, H, false));
    let mut seed = 1u32;
    let sent: Vec<u32> = (0..W * H).map(|_| { seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223); seed & 0xFF_FFFF }).collect();
    let source = Texture::source(&mut list, BGRX, W, H, sent.as_ptr() as *const u8);
    source.upload(Rect::new(0, 0, W as i32, H as i32));

    let copy = |l: &mut List, to: &Texture, from: &Texture| l.add(COPY, 0, &[to.id, 0, 0, 0, 0, from.id, 0, 0, 0, 0, W as u32, H as u32, 1]);
    // ก๊อปพร้อมย่อขยาย เฉลี่ยสีระหว่างจุด
    let stretch = |l: &mut List, to: &Texture, from: &Texture| {
        let mut words = alloc::vec![0xF | 1 << 8, 0, 0];
        for (t, w, h) in [(to, W, H), (from, W / 2, H / 2)] {
            words.extend([t.id, 0, BGRX, 0, 0, 0, w as u32, h as u32, 1]);
        }
        l.add(BLIT, 0, &words);
    };
    copy(&mut list, &b, &source);
    list.run()?;
    let got = b.read(Rect::new(0, 0, W as i32, H as i32))?;
    let wrong = got.iter().zip(&sent).filter(|(x, y)| **x & 0xFF_FFFF != **y).count();
    out.push_str(&format!("copy:    {} of {} points wrong\n", wrong, W * H));
    if wrong > 0 {
        return Err(String::from("the picture from the card is not right"));
    }

    // ทำซ้ำจนนานพอ เพราะ QEMU ดูว่าการ์ดเสร็จหรือยังทุก 10 ms
    const ROUNDS: usize = 500;
    let mut speed = |label: &str, make: &dyn Fn(&mut List, usize), cpu: u64| -> Outcome<()> {
        list.clear();
        (0..ROUNDS).for_each(|i| make(&mut list, i));
        let start = cycles();
        list.run()?;
        let card = micros(cycles() - start) / ROUNDS as u64;
        out.push_str(&format!("{:<8} card {:>5} us   CPU (one core) {:>5} us\n", label, card, cpu));
        Ok(())
    };
    let time = |work: &mut dyn FnMut()| {
        let start = cycles();
        (0..10).for_each(|_| work());
        micros(cycles() - start) / 10
    };
    let mut target = alloc::vec![0u32; W * H];
    let filling = time(&mut || core::hint::black_box(&mut target).fill(0xFF0033));
    let copying = time(&mut || core::hint::black_box(&mut target).copy_from_slice(&sent));
    let format = crate::gfx::PixelFormat { red_shift: 16, green_shift: 8, blue_shift: 0 };
    let scaling = time(&mut || {
        let mut c = crate::gfx::Canvas::new(core::hint::black_box(&mut target), W, H, W, format);
        c.draw_image(Rect::new(0, 0, W as i32, H as i32), W / 2, H / 2, &sent);
    });
    speed("copy", &|l, i| if i % 2 == 0 { copy(l, &b, &a) } else { copy(l, &a, &b) }, copying)?;
    speed("enlarge", &|l, i| stretch(l, if i % 2 == 0 { &b } else { &a }, &source), scaling)?;
    // เปลี่ยนเป้าวาดชั่วคราวจึงระบายสีได้ แล้ว compose.rs ตั้งเป้าของมันเองทุกเฟรมอยู่แล้ว
    speed("fill", &|l, i| { if i == 0 { l.target(&a); } l.wipe([(i % 2) as f32, 0.0, 0.0, 1.0]) }, filling)?;
    list.clear();
    for t in [a, b, source] {
        t.drop_from(&mut list, false);
    }
    list.run()?;
    free_textures();
    virtio_gpu::finish();
    Ok(())
}
