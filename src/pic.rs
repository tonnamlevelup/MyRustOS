// pic.rs — ชิป PIC (ส่งสัญญาณ IRQ จากอุปกรณ์เข้า CPU) และ PIT (ตัวจับเวลา)
//
// แนวคิด OS:
// - PIC 8259 มีสองตัวต่อกัน (master + slave) รับสายสัญญาณจากอุปกรณ์ได้ 16 เส้น เรียก IRQ 0-15
//   IRQ 0 = ตัวจับเวลา, IRQ 1 = คีย์บอร์ด, IRQ 2 = สายต่อไป slave, IRQ 12 = เมาส์ PS/2
// - ค่าเริ่มต้นจาก BIOS ส่ง IRQ 0-7 เป็น interrupt หมายเลข 8-15 ซึ่งชนกับ exception ของ CPU
//   (เช่น 8 = double fault) จึงต้อง "remap" ย้ายไปไว้ที่ 32-47
// - หลังจัดการ IRQ เสร็จต้องส่ง EOI (End Of Interrupt) บอก PIC ไม่งั้น PIC จะไม่ส่ง IRQ ตัวถัดไปมาอีก
// - PIT 8254 = ตัวจับเวลา นับลงจาก 1,193,182 ครั้งต่อวินาที ตั้งตัวหารให้มันส่ง IRQ 0 ได้ 100 ครั้งต่อวินาที
//   นับจำนวนครั้งไว้ก็รู้ว่าเปิดเครื่องมานานเท่าไร (uptime)

use crate::port::{inb, outb};
use core::sync::atomic::{AtomicU64, Ordering};

const MASTER_COMMAND: u16 = 0x20;
const MASTER_DATA: u16 = 0x21;
const SLAVE_COMMAND: u16 = 0xA0;
const SLAVE_DATA: u16 = 0xA1;
const EOI: u8 = 0x20;

pub const TIMER_HZ: u64 = 100;
const PIT_FREQUENCY: u64 = 1_193_182;

// AtomicU64 = ตัวเลขที่อ่าน/เขียนจากหลายที่พร้อมกันได้อย่างปลอดภัย (ที่นี่: interrupt เขียน, main loop อ่าน)
static TICKS: AtomicU64 = AtomicU64::new(0);
// นาฬิกาละเอียด: ระหว่าง tick (10 ms) ดูตัวนับรอบของ CPU (TSC) ว่าเดินมาแล้วเท่าไร
static TICK_AT: AtomicU64 = AtomicU64::new(0); // TSC ตอน tick ล่าสุด
static PER_TICK: AtomicU64 = AtomicU64::new(0); // หนึ่ง tick เดินไปกี่รอบ (เฉลี่ย)
static MARK: AtomicU64 = AtomicU64::new(0);
static LATEST: AtomicU64 = AtomicU64::new(0);

pub fn init() {
    // ส่ง "ICW" (Initialization Command Word) 4 ตัวตามลำดับที่ชิปกำหนด
    outb(MASTER_COMMAND, 0x11); // ICW1: เริ่มตั้งค่าใหม่ และจะมี ICW4
    io_wait();
    outb(SLAVE_COMMAND, 0x11);
    io_wait();
    outb(MASTER_DATA, 32); // ICW2: IRQ 0-7 → interrupt 32-39
    io_wait();
    outb(SLAVE_DATA, 40); // IRQ 8-15 → interrupt 40-47
    io_wait();
    outb(MASTER_DATA, 1 << 2); // ICW3: master รู้ว่า slave ต่ออยู่ที่สาย IRQ 2
    io_wait();
    outb(SLAVE_DATA, 2); // slave รู้ว่าตัวเองคือหมายเลข 2
    io_wait();
    outb(MASTER_DATA, 0x01); // ICW4: โหมด 8086
    io_wait();
    outb(SLAVE_DATA, 0x01);
    io_wait();

    // mask = บิตที่เป็น 1 คือ "ปิด" IRQ นั้น
    // master: เปิด IRQ 0 (timer), 1 (keyboard), 2 (สายไป slave) → 1111_1000
    // slave: เปิดเฉพาะ IRQ 12 (เมาส์) ซึ่งเป็นบิต 4 ของ slave → 1110_1111
    outb(MASTER_DATA, 0b1111_1000);
    let disk = crate::ata::INTERRUPTS.load(Ordering::Relaxed); // IRQ 14 = ดิสก์ IDE ช่องแรก
    outb(SLAVE_DATA, if disk { 0b1010_1111 } else { 0b1110_1111 });

    // ตั้ง PIT ช่อง 0: โหมด 3 (คลื่นสี่เหลี่ยม) ส่งตัวหารทีละไบต์ (ล่างก่อนบน)
    let divisor = PIT_FREQUENCY / TIMER_HZ;
    outb(0x43, 0x36);
    outb(0x40, divisor as u8); // as u8 = เอาแค่ 8 บิตล่าง
    outb(0x40, (divisor >> 8) as u8);
}

// เขียนพอร์ต 0x80 (ไม่มีใครใช้) เพื่อหน่วงเวลานิดหน่อยให้ชิปเก่าทันรับคำสั่ง
fn io_wait() {
    outb(0x80, 0);
}

// ถูกเรียกจาก interrupts.rs เมื่อ IRQ เข้ามา (ตอนนี้ interrupt ปิดอยู่ จึงไม่มีอะไรมาขัดซ้อน)
pub fn handle_irq(irq: u8) {
    // IRQ 7 และ 15 อาจเป็น "spurious" (สัญญาณหลอก) ต้องเช็กกับ PIC ก่อนว่ามีจริงไหม
    if irq == 7 && !in_service(MASTER_COMMAND, 7) {
        return; // หลอก: ห้ามส่ง EOI
    }
    if irq == 15 && !in_service(SLAVE_COMMAND, 7) {
        outb(MASTER_COMMAND, EOI); // master ไม่รู้ว่าหลอก ต้องบอก master อย่างเดียว
        return;
    }

    match irq {
        0 => {
            let clock = unsafe { core::arch::x86_64::_rdtsc() };
            if TICKS.load(Ordering::Relaxed) % 64 == 0 {
                let before = MARK.swap(clock, Ordering::Relaxed);
                if before != 0 {
                    let (new, old) = (clock.wrapping_sub(before) / 64, PER_TICK.load(Ordering::Relaxed));
                    PER_TICK.store(if old == 0 { new } else { (old * 7 + new.min(old * 4)) / 8 }, Ordering::Relaxed);
                }
            }
            TICK_AT.store(clock, Ordering::Release); // ก่อนนับ tick: คนที่อ่านตรงกลางได้เวลาช้าไปนิดเดียว ไม่ล้ำหน้า
            TICKS.fetch_add(1, Ordering::Release);
        }
        1 | 12 => crate::ps2::handle_irq(),
        14 => crate::ata::handle_irq(),
        _ => {}
    }

    if irq >= 8 {
        outb(SLAVE_COMMAND, EOI);
    }
    outb(MASTER_COMMAND, EOI);
}

// อ่าน ISR (In-Service Register) ว่า IRQ นั้นกำลังถูกจัดการอยู่จริงไหม
fn in_service(command_port: u16, bit: u8) -> bool {
    outb(command_port, 0x0B);
    inb(command_port) & (1 << bit) != 0
}

// เวลาตั้งแต่เปิดเครื่องเป็นนาโนวินาที ไม่ถอยหลังแม้ถามคนละคอร์
pub fn nanoseconds() -> u64 {
    const TICK: u64 = 1_000_000_000 / TIMER_HZ;
    let (tick, at) = loop {
        let tick = TICKS.load(Ordering::Acquire);
        let at = TICK_AT.load(Ordering::Acquire);
        if TICKS.load(Ordering::Acquire) == tick {
            break (tick, at);
        }
    };
    let part = match PER_TICK.load(Ordering::Relaxed) {
        0 => 0,
        per => (unsafe { core::arch::x86_64::_rdtsc() }.saturating_sub(at).min(per) * TICK / per).min(TICK - 1),
    };
    let now = tick * TICK + part;
    LATEST.fetch_max(now, Ordering::Relaxed).max(now)
}

// จำนวนรอบ CPU → นาโนวินาที
pub fn cycles_to_nanoseconds(cycles: u64) -> u64 {
    match PER_TICK.load(Ordering::Relaxed) {
        0 => 0,
        per => (cycles as u128 * (1_000_000_000 / TIMER_HZ) as u128 / per as u128) as u64,
    }
}

pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}
