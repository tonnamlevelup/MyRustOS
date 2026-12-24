// profile.rs — ตัววัดว่าโปรแกรม user ใช้เวลาอยู่ที่ฟังก์ชันไหน (sampling profiler)
//
// แนวคิด: ทุกครั้งที่นาฬิกา (timer 100 ครั้ง/วินาที) ขัดจังหวะโปรแกรมที่อยู่ใน ring 3 เราจดที่อยู่คำสั่ง (rip) ไว้
// ฟังก์ชันที่กินเวลามากจะถูกจดบ่อย พอนับรวมแล้วเรียงจากมากไปน้อย ก็รู้ว่าช้าตรงไหน
// (เอาที่อยู่ไปเทียบชื่อฟังก์ชันด้วย llvm-symbolizer กับไฟล์ .elf ที่ยังไม่ตัดชื่อทิ้ง)
// ทำงานใน interrupt จึงห้ามแตะ heap: ใช้ array คงที่ + ตัวนับแบบ atomic เท่านั้น

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const SLOTS: usize = 8192; // จำ 8192 ครั้งล่าสุด (~82 วินาทีที่โปรแกรมทำงานเต็ม)
static SAMPLES: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static NEXT: AtomicUsize = AtomicUsize::new(0);

pub fn sample(rip: u64) {
    let i = NEXT.fetch_add(1, Ordering::Relaxed) % SLOTS;
    SAMPLES[i].store(rip, Ordering::Relaxed);
}

// ล้างของเก่า เริ่มจดใหม่
pub fn reset() {
    for s in SAMPLES.iter() {
        s.store(0, Ordering::Relaxed);
    }
    NEXT.store(0, Ordering::Relaxed);
}

// สรุป: ที่อยู่ที่เจอบ่อยสุด (ปัดเป็นช่วง 64 ไบต์ ให้คำสั่งในฟังก์ชันเดียวกันรวมกลุ่มกัน)
pub fn report(top: usize) -> String {
    let mut all: Vec<u64> = SAMPLES.iter().map(|s| s.load(Ordering::Relaxed)).filter(|&r| r != 0).map(|r| r & !63).collect();
    let total = all.len();
    all.sort_unstable();
    let mut counts: Vec<(usize, u64)> = Vec::new();
    let mut i = 0;
    while i < all.len() {
        let mut j = i;
        while j < all.len() && all[j] == all[i] {
            j += 1;
        }
        counts.push((j - i, all[i]));
        i = j;
    }
    counts.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let mut out = format!("{} samples\n", total);
    for (n, rip) in counts.iter().take(top) {
        out.push_str(&format!("{:5} {:#x}\n", n, rip));
    }
    out
}
