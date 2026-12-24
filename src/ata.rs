// ata.rs — ไดรเวอร์ฮาร์ดดิสก์แบบ ATA (IDE) โหมด DMA (มี PIO เป็นทางสำรอง)
//
// แนวคิด OS:
// - ฮาร์ดดิสก์แบ่งเป็น "sector" ละ 512 ไบต์ เรียกด้วยเลขลำดับ (LBA = Logical Block Address) 0, 1, 2, ...
//   อ่าน/เขียนได้ทีละ sector เท่านั้น (อยากแก้ 1 ไบต์ก็ต้องเขียนทั้ง 512 ไบต์)
// - ATA ช่องแรก (primary) คุยผ่าน I/O port 0x1F0-0x1F7 แบบเดียวกับคีย์บอร์ด:
//   บอกเลข sector + จำนวน แล้วสั่ง "อ่าน" (0x20) หรือ "เขียน" (0x30) จากนั้นรับ/ส่งข้อมูลทีละ 2 ไบต์ผ่าน 0x1F0
// - PIO (Programmed I/O) = CPU ขนข้อมูลเองทีละคำ: ง่ายที่สุดแต่ช้า ยิ่งในเครื่องจำลองทุกการแตะพอร์ตต้องออกไปถาม QEMU
// - DMA (Direct Memory Access) = บอกตัวควบคุมว่าข้อมูลอยู่ตรงไหนใน RAM แล้วมันขนเองทีละ 128 KB CPU แค่รอผล
//   ตัวควบคุม IDE ที่ทำ DMA ได้ (เช่น Intel PIIX) เรียกว่า bus master: มีพอร์ต 8 พอร์ตต่อช่อง (คำสั่ง สถานะ ที่อยู่ตาราง PRDT)
//   PRDT = ตารางบอกว่าข้อมูลอยู่ช่วงไหนของ RAM บ้าง ช่วงละไม่เกิน 64 KB และห้ามคร่อมเส้นแบ่ง 64 KB
// - ใน QEMU: -drive file=disk.img,format=raw,index=0,media=disk = ไฟล์ disk.img กลายเป็นดิสก์ช่องนี้
//   (แผ่น CD ที่บูตอยู่ช่องที่สอง 0x170 จึงไม่ชนกัน)

use crate::port::{inb, inw, outb, outl, read_words, write_words};
use crate::spin::SpinLock;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, Ordering};

const DATA: u16 = 0x1F0;
const SECTOR_COUNT: u16 = 0x1F2;
const LBA_LOW: u16 = 0x1F3;
const LBA_MID: u16 = 0x1F4;
const LBA_HIGH: u16 = 0x1F5;
const DRIVE: u16 = 0x1F6;
const STATUS: u16 = 0x1F7; // อ่าน = สถานะ
const COMMAND: u16 = 0x1F7; // เขียน = คำสั่ง
const CONTROL: u16 = 0x3F6;

const BUSY: u8 = 1 << 7; // ดิสก์กำลังทำงาน ห้ามยุ่ง
const READY_FOR_DATA: u8 = 1 << 3; // DRQ: พร้อมรับ/ส่งข้อมูล
const ERROR: u8 = 1 << 0;
const FAULT: u8 = 1 << 5;

const CMD_READ: u8 = 0x20;
const CMD_WRITE: u8 = 0x30;
const CMD_READ_DMA: u8 = 0xC8;
const CMD_WRITE_DMA: u8 = 0xCA;
const CMD_FLUSH: u8 = 0xE7; // บอกดิสก์ให้เขียนข้อมูลที่พักไว้ใน cache ลงจานจริง
const CMD_IDENTIFY: u8 = 0xEC;

pub const SECTOR_SIZE: usize = 512;
const TIMEOUT: u32 = 1_000_000;

#[derive(Clone, Copy, Debug)]
pub enum DiskError {
    Timeout,
    DeviceError,
    OutOfRange,
}

impl DiskError {
    pub fn message(self) -> &'static str {
        match self {
            DiskError::Timeout => "disk did not answer",
            DiskError::DeviceError => "disk reported an error",
            DiskError::OutOfRange => "sector out of range",
        }
    }
}

pub struct AtaDisk {
    pub sectors: u32, // ขนาดดิสก์เป็นจำนวน sector
    dma: Option<SpinLock<Dma>>,
}

const DMA_BYTES: usize = 128 * 1024; // = 256 sector มากสุดของคำสั่งเดียวแบบ LBA 28 บิต

// ที่พักข้อมูล: เริ่มตรงขอบ 64 KB จึงเป็นสองช่วงพอดีที่ไม่คร่อมเส้นแบ่ง
#[repr(C, align(65536))]
struct Buffer([u8; DMA_BYTES]);

#[repr(C, align(16))]
struct Prdt([u32; 4]); // สองรายการ: ที่อยู่, ขนาด (0 = 64 KB) + บิต 31 = รายการสุดท้าย

struct Dma {
    port: u16, // พอร์ตของ bus master: +0 คำสั่ง, +2 สถานะ, +4 ที่อยู่ PRDT
    buffer: Box<Buffer>,
    prdt: Box<Prdt>,
}

impl Dma {
    // ตัวควบคุม IDE ที่เป็น bus master (prog-if บิต 7) และช่องแรกใช้พอร์ตมาตรฐาน 0x1F0 (บิต 0 = 0)
    fn find() -> Option<Dma> {
        let device = [0x80, 0x8A].iter().find_map(|&p| crate::pci::find_class(0x01, 0x01, p).into_iter().next())?;
        let bar = device.bar(4);
        if bar & 1 == 0 || bar & !3 == 0 {
            return None;
        }
        device.enable_io_and_dma();
        // vec → Box: จองบน heap ตรง ๆ (Box::new จะวาง 128 KB บน stack ก่อน)
        // SAFETY: ทุกบิตเป็น 0 เป็นค่าที่ถูกต้องของ Buffer, heap วางตาม align ของชนิด
        let buffer = unsafe {
            let layout = core::alloc::Layout::new::<Buffer>();
            let p = alloc::alloc::alloc_zeroed(layout) as *mut Buffer;
            if p.is_null() || p as u64 + layout.size() as u64 > 1 << 32 {
                return None; // ตัวควบคุมนี้รู้จักที่อยู่แค่ 32 บิต
            }
            Box::from_raw(p)
        };
        Some(Dma { port: (bar & !3) as u16, buffer, prdt: Box::new(Prdt([0; 4])) })
    }

    // ให้ตัวควบคุมขนข้อมูล bytes ไบต์ระหว่าง buffer กับดิสก์ (คำสั่งของดิสก์ส่งโดย command)
    fn run(&mut self, bytes: usize, to_disk: bool, command: impl FnOnce() -> Result<(), DiskError>) -> Result<(), DiskError> {
        let at = self.buffer.0.as_ptr() as u32;
        let first = bytes.min(65536);
        let size = |n: usize| (n as u32) & 0xFFFF; // 64 KB เขียนเป็น 0
        const LAST: u32 = 1 << 31;
        self.prdt.0 = if bytes > first { [at, size(first), at + 65536, size(bytes - first) | LAST] } else { [at, size(first) | LAST, 0, 0] };
        let direction = if to_disk { 0 } else { 8 }; // มองจาก RAM: อ่านดิสก์ = เขียนลง RAM
        outb(self.port, direction); // หยุดของเก่า + ตั้งทิศ
        outl(self.port + 4, self.prdt.0.as_ptr() as u32);
        outb(self.port + 2, inb(self.port + 2) | 0b110); // เขียน 1 = ล้างธง "เสร็จ" กับ "ผิดพลาด"
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst); // ข้อมูลต้องอยู่ใน RAM จริงก่อนสั่งเริ่ม
        crate::tasks::expect_disk();
        command()?;
        outb(self.port, direction | 1); // เริ่ม
        // บิต 0 ของสถานะ = กำลังขนอยู่ พอครบมันดับเอง แล้วค่อยถามผลจากดิสก์
        let mut status = inb(self.port + 2);
        let mut tries = 0;
        if INTERRUPTS.load(Ordering::Relaxed) && crate::tasks::can_sleep() {
            // หลับจนดิสก์เรียก: ถามสถานะทีหนึ่งใน QEMU แพงมาก และคอร์นี้เอาไปทำอย่างอื่นได้
            let end = crate::pic::ticks() + 10 * crate::pic::TIMER_HZ;
            while status & 0b11 == 0b01 && tries < TIMEOUT {
                crate::tasks::wait_disk();
                status = inb(self.port + 2);
                tries = if crate::pic::ticks() < end { 0 } else { TIMEOUT };
            }
        }
        while status & 0b11 == 0b01 && tries < TIMEOUT {
            core::hint::spin_loop();
            status = inb(self.port + 2);
            tries += 1;
        }
        let mut result = if tries < TIMEOUT { wait_not_busy() } else { Err(DiskError::Timeout) };
        outb(self.port, direction); // หยุด
        core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
        if status & 0b10 != 0 {
            result = Err(DiskError::DeviceError);
        }
        result
    }
}

// ดิสก์ส่ง interrupt (IRQ 14) เมื่อทำเสร็จ ใช้เฉพาะดิสก์ที่ทำ DMA ได้
pub static INTERRUPTS: AtomicBool = AtomicBool::new(false);

pub fn handle_irq() {
    inb(STATUS); // อ่านสถานะ = บอกดิสก์ว่ารับทราบแล้ว
    crate::tasks::disk_done();
}

// หาดิสก์: ส่งคำสั่ง IDENTIFY ถ้ามีดิสก์ มันจะตอบข้อมูล 512 ไบต์ที่บอกขนาด ฯลฯ
pub fn detect() -> Option<AtaDisk> {
    outb(CONTROL, 0x02); // ปิด interrupt ของดิสก์ (เราใช้วิธีวนถามสถานะเอา)
    outb(DRIVE, 0xA0); // เลือกดิสก์ตัวหลัก (master)
    delay();
    outb(SECTOR_COUNT, 0);
    outb(LBA_LOW, 0);
    outb(LBA_MID, 0);
    outb(LBA_HIGH, 0);
    outb(COMMAND, CMD_IDENTIFY);
    if inb(STATUS) == 0 {
        return None; // สถานะ 0 = ไม่มีอุปกรณ์ต่ออยู่
    }
    wait_not_busy().ok()?;
    // ถ้า LBA_MID/HIGH ไม่เป็น 0 แปลว่าเป็นไดรฟ์แบบอื่น (เช่น CD-ROM) ไม่ใช่ฮาร์ดดิสก์
    if inb(LBA_MID) != 0 || inb(LBA_HIGH) != 0 {
        return None;
    }
    wait_data().ok()?;
    let mut info = [0u16; 256];
    for word in info.iter_mut() {
        *word = inw(DATA);
    }
    // คำที่ 60-61 = จำนวน sector ทั้งหมดที่เข้าถึงแบบ LBA 28 บิตได้
    let sectors = info[60] as u32 | (info[61] as u32) << 16;
    if sectors == 0 {
        return None;
    }
    // คำที่ 49 บิต 8 = ดิสก์ทำ DMA ได้
    let dma = if info[49] & 1 << 8 != 0 { Dma::find() } else { None };
    serial_println!("disk: IDE {}", if dma.is_some() { "with DMA" } else { "without DMA (slow)" });
    if dma.is_some() {
        INTERRUPTS.store(true, Ordering::Relaxed); // pic.rs เปิดสาย IRQ 14 ให้
        outb(CONTROL, 0);
    }
    Some(AtaDisk { sectors, dma: dma.map(SpinLock::new) })
}

impl AtaDisk {
    // หลาย sector ต่อกัน (ความยาวเป็นจำนวนเท่าของ 512)
    pub fn read_many(&self, lba: u32, buffer: &mut [u8]) -> Result<(), DiskError> {
        let mut lba = lba;
        for part in buffer.chunks_mut(DMA_BYTES) {
            let fast = self.dma.as_ref().is_some_and(|dma| {
                let mut dma = dma.lock();
                let done = dma.run(part.len(), false, || self.start(lba, part.len() / SECTOR_SIZE, CMD_READ_DMA)).is_ok();
                if done {
                    part.copy_from_slice(&dma.buffer.0[..part.len()]);
                }
                done
            });
            if !fast {
                for (i, sector) in part.chunks_exact_mut(SECTOR_SIZE).enumerate() {
                    // try_into = แปลง &mut [u8] (ยาวไม่รู้) เป็น &mut [u8; 512] (ยาวตายตัว) ถ้ายาวไม่ตรงได้ Err
                    self.read(lba + i as u32, sector.try_into().unwrap())?;
                }
            }
            lba += (part.len() / SECTOR_SIZE) as u32;
        }
        Ok(())
    }

    pub fn write_many(&self, lba: u32, buffer: &[u8]) -> Result<(), DiskError> {
        let mut lba = lba;
        for part in buffer.chunks(DMA_BYTES) {
            let fast = self.dma.as_ref().is_some_and(|dma| {
                let mut dma = dma.lock();
                dma.buffer.0[..part.len()].copy_from_slice(part);
                dma.run(part.len(), true, || self.start(lba, part.len() / SECTOR_SIZE, CMD_WRITE_DMA)).is_ok()
            });
            if !fast {
                for (i, sector) in part.chunks_exact(SECTOR_SIZE).enumerate() {
                    self.write(lba + i as u32, sector.try_into().unwrap())?;
                }
            }
            lba += (part.len() / SECTOR_SIZE) as u32;
        }
        Ok(())
    }

    pub fn read(&self, lba: u32, buffer: &mut [u8; SECTOR_SIZE]) -> Result<(), DiskError> {
        self.start(lba, 1, CMD_READ)?;
        wait_data()?;
        // ข้อมูลมาทีละ 2 ไบต์ (little endian: ไบต์ต่ำมาก่อน) สั่งครั้งเดียวได้ทั้ง sector
        read_words(DATA, buffer);
        Ok(())
    }

    pub fn write(&self, lba: u32, buffer: &[u8; SECTOR_SIZE]) -> Result<(), DiskError> {
        self.start(lba, 1, CMD_WRITE)?;
        wait_data()?;
        write_words(DATA, buffer);
        wait_not_busy()?;
        Ok(())
    }

    // เขียนข้อมูลที่ดิสก์พักไว้ลงจริง (เรียกหลังเขียนชุดใหญ่เสร็จ)
    pub fn flush(&self) -> Result<(), DiskError> {
        wait_not_busy()?;
        outb(DRIVE, 0xE0);
        crate::tasks::expect_disk();
        outb(COMMAND, CMD_FLUSH);
        if INTERRUPTS.load(Ordering::Relaxed) && crate::tasks::can_sleep() {
            let end = crate::pic::ticks() + 30 * crate::pic::TIMER_HZ; // เทของที่ดิสก์พักไว้ทั้งหมด: อาจนาน
            while inb(STATUS) & BUSY != 0 && crate::pic::ticks() < end {
                crate::tasks::wait_disk();
            }
        }
        wait_not_busy()
    }

    // ตั้งค่าเลข sector (LBA 28 บิต แบ่งใส่ 4 พอร์ต) แล้วส่งคำสั่ง
    fn start(&self, lba: u32, count: usize, command: u8) -> Result<(), DiskError> {
        if lba as u64 + count as u64 > self.sectors as u64 {
            return Err(DiskError::OutOfRange);
        }
        wait_not_busy()?;
        outb(DRIVE, 0xE0 | ((lba >> 24) & 0x0F) as u8); // 0xE0 = master + โหมด LBA, 4 บิตบนสุดของ LBA
        outb(SECTOR_COUNT, count as u8); // 256 = 0
        outb(LBA_LOW, lba as u8);
        outb(LBA_MID, (lba >> 8) as u8);
        outb(LBA_HIGH, (lba >> 16) as u8);
        outb(COMMAND, command);
        Ok(())
    }
}

// อ่านพอร์ตสถานะ 4 ครั้ง = หน่วงเวลา ~400 นาโนวินาที ตามที่สเปกให้รอหลังเลือกดิสก์
fn delay() {
    for _ in 0..4 {
        inb(STATUS);
    }
}

fn wait_not_busy() -> Result<(), DiskError> {
    for _ in 0..TIMEOUT {
        let status = inb(STATUS);
        if status & BUSY == 0 {
            if status & (ERROR | FAULT) != 0 {
                return Err(DiskError::DeviceError);
            }
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(DiskError::Timeout)
}

fn wait_data() -> Result<(), DiskError> {
    for _ in 0..TIMEOUT {
        let status = inb(STATUS);
        if status & (ERROR | FAULT) != 0 {
            return Err(DiskError::DeviceError);
        }
        if status & BUSY == 0 && status & READY_FOR_DATA != 0 {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(DiskError::Timeout)
}
