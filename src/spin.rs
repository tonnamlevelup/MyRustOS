// spin.rs — กุญแจแบบหมุนรอ (spinlock) ให้ข้อมูลหนึ่งชิ้นถูกใช้ได้ทีละคน
//
// แนวคิด OS:
// - ตัวแปร global (static) ใช้ได้จากทุกที่ในเคอร์เนล ปัญหาคือถ้าสองที่ใช้พร้อมกัน
//   เช่น โค้ดปกติกำลังเขียนจอครึ่งบรรทัด แล้ว interrupt แทรกเข้ามาเขียนจอบ้าง ข้อความจะตีกันพัง
// - กุญแจแก้ปัญหานี้: ก่อนใช้ข้อมูลต้อง "ล็อก" ก่อน ถ้ามีคนล็อกอยู่ก็วนรอจนกว่าเขาจะปล่อย
// - "spin" = รอด้วยการวนถามซ้ำ ๆ หลายคอร์อาจขอกุญแจเดียวกันพร้อมกันจริง ๆ คำสั่ง atomic ตัดสินว่าใครได้
//
// แนวคิด Rust:
// - Rust ห้ามแก้ไข static ตรง ๆ เพราะเช็กไม่ได้ว่าจะมีคนใช้ซ้อนกันไหม
//   เราจึงสร้าง type ที่ "รับรอง" เองว่าการเข้าถึงผ่านกุญแจนี้ปลอดภัย แล้วบอก Rust ด้วย unsafe impl Sync
// - lock() คืน "guard" (ผู้ถือกุญแจ) ใช้ guard แทนข้อมูลจริงได้เลย
//   พอ guard หมดอายุ (จบบล็อก { } ที่สร้างมัน) Rust เรียก drop ให้อัตโนมัติ ซึ่งเราใช้ปลดล็อก
//   จึงไม่มีทางลืมปลดล็อก แนวคิดนี้เรียกว่า RAII

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

// <T> = generic: SpinLock ใช้ห่อข้อมูลได้ทุก type เช่น SpinLock<Writer>, SpinLock<u32>
pub struct SpinLock<T> {
    owner: AtomicU64, // rsp ของคนที่ถืออยู่ (0 = ไม่รู้): คนรอจะได้ยก CPU ให้ถูกคน (tasks.rs)
    locked: AtomicBool, // AtomicBool = bool ที่ CPU อ่าน-เขียนได้ในจังหวะเดียว ไม่มีใครแทรกกลางทางได้
    data: UnsafeCell<T>, // UnsafeCell = ทางเดียวใน Rust ที่ยอมให้แก้ข้อมูลผ่าน & ธรรมดาได้ (ต้องใช้ unsafe)
}

// บอก Rust ว่า SpinLock ใช้ร่วมกันจากหลายที่ได้ปลอดภัย (เพราะเรามีกุญแจคุมอยู่)
// T: Send = ข้อมูลข้างในต้องย้ายข้ามเธรดได้ (เงื่อนไขมาตรฐานของ lock ทุกแบบ)
unsafe impl<T: Send> Sync for SpinLock<T> {}

impl<T: Default> Default for SpinLock<T> {
    fn default() -> SpinLock<T> {
        SpinLock::new(T::default())
    }
}

impl<T> SpinLock<T> {
    // const fn ทำให้สร้างใน static ได้ (static ต้องรู้ค่าตั้งแต่ตอนคอมไพล์)
    pub const fn new(data: T) -> SpinLock<T> {
        SpinLock { owner: AtomicU64::new(0), locked: AtomicBool::new(false), data: UnsafeCell::new(data) }
    }

    // '_ = lifetime: บอกว่า guard มีอายุได้ไม่เกินตัว SpinLock ที่มันยืมมา (ให้ Rust หาชื่อให้เอง)
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        // compare_exchange(false, true) = "ถ้ายังเป็น false (ไม่มีใครล็อก) ให้เปลี่ยนเป็น true แล้วบอกว่าสำเร็จ"
        // ทำในคำสั่ง CPU เดียว (lock cmpxchg) จึงไม่มีทางที่สองคนจะล็อกได้พร้อมกัน
        // Acquire = ห้าม CPU เลื่อนการอ่าน/เขียนข้อมูลข้างในขึ้นไปทำก่อนได้กุญแจ
        while self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            // เจ้าของอาจกำลังทำอยู่บนคอร์อื่นและใกล้ปล่อยแล้ว: วนดูสั้น ๆ ก่อน (ถูกกว่าสลับงาน)
            if crate::tasks::cores() > 1 {
                for _ in 0..200 {
                    if !self.locked.load(Ordering::Relaxed) {
                        break;
                    }
                    core::hint::spin_loop(); // คำสั่ง pause: บอก CPU ว่ากำลังรอ ลดการแย่งหน่วยความจำ
                }
                if !self.locked.load(Ordering::Relaxed) {
                    continue;
                }
            }
            crate::tasks::relax_for(self.owner.load(Ordering::Relaxed)); // ยังมีคนถืออยู่: ยกเวลาให้งานอื่น (เจ้าของกุญแจจะได้ทำจนปล่อย)
        }
        self.owner.store(crate::tasks::here(), Ordering::Relaxed);
        SpinLockGuard { lock: self }
    }

    // ลองล็อกครั้งเดียว ไม่รอ: ได้กุญแจคืน Some(guard), มีคนถืออยู่คืน None
    // ใช้ในที่ที่ห้ามรอ เช่น panic handler (ถ้ารอ อาจค้างตลอดไป)
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        if self.locked.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            self.owner.store(crate::tasks::here(), Ordering::Relaxed);
            Some(SpinLockGuard { lock: self })
        } else {
            None
        }
    }
}

// กุญแจแบบหลับรอ: ใช้กับงานที่ถือนานเป็นมิลลิวินาที (อ่านเขียนดิสก์) คนรอหลับจริง ไม่วนกิน CPU
pub struct SleepLock {
    held: AtomicBool,
}

pub struct SleepGuard<'a>(&'a SleepLock);

impl SleepLock {
    pub const fn new() -> SleepLock {
        SleepLock { held: AtomicBool::new(false) }
    }

    pub fn lock(&self) -> SleepGuard<'_> {
        loop {
            let seen = crate::tasks::event_count(); // ก่อนลอง: ปล่อยระหว่างนั้นก็ไม่พลาด
            if self.held.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok() {
                return SleepGuard(self);
            }
            if crate::tasks::can_sleep() {
                crate::tasks::wait_on(seen, u64::MAX, crate::tasks::bell(self, 0));
                if crate::tasks::should_stop() {
                    crate::tasks::yield_now(); // งานที่ถูกสั่งหยุดหลับไม่ได้ แต่ยังต้องรอให้ได้กุญแจ
                }
            } else {
                core::hint::spin_loop();
            }
        }
    }
}

impl Drop for SleepGuard<'_> {
    fn drop(&mut self) {
        self.0.held.store(false, Ordering::Release);
        crate::tasks::ring(crate::tasks::bell(self.0, 0));
    }
}

pub struct SpinLockGuard<'a, T> {
    lock: &'a SpinLock<T>,
}

// Deref = ทำให้ใช้ guard เหมือนเป็นข้อมูลข้างในได้เลย เช่น guard.set_color(...) แทน guard.data.set_color(...)
impl<T> Deref for SpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // ปลอดภัยเพราะตอนนี้เราถือกุญแจอยู่คนเดียว
        unsafe { &*self.lock.data.get() }
    }
}

// DerefMut = แบบเดียวกันแต่แก้ไขได้
impl<T> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *self.lock.data.get() }
    }
}

// Drop = โค้ดที่ Rust เรียกให้เองตอน guard หมดอายุ: ปลดล็อก
impl<T> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        // Release = ทุกอย่างที่เราแก้ไขไว้ต้องเสร็จก่อน คนถัดไปจะเห็นข้อมูลครบ
        self.lock.locked.store(false, Ordering::Release);
    }
}
