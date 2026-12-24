// main.rs — เคอร์เนลทดลองตัวแรก
//
// #![no_std]  = ไม่ใช้ไลบรารีมาตรฐานของ Rust (เพราะไม่มี OS ให้พึ่ง เราคือ OS เอง)
// #![no_main] = ไม่มี main() แบบปกติ จุดเริ่มคือ kernel_main ที่ boot.s เรียก
#![no_std]
#![no_main]

// extern crate alloc = ใช้ส่วน alloc ของไลบรารี Rust (Vec, String, Box, format!) ได้ เพราะเรามี heap แล้ว
extern crate alloc;

// mod ชื่อ; = บอก Rust ว่ามีโมดูลอยู่ในไฟล์ src/ชื่อ.rs ให้เอามารวมด้วย
// #[macro_use] = ให้ macro ที่ประกาศในโมดูลนั้น (print!, println!, serial_println!) ใช้ได้ทุกที่
// macro ใน Rust ใช้ได้เฉพาะโค้ดที่อยู่ "ถัดลงมา" จึงต้องประกาศสองโมดูลนี้ไว้บนสุด
#[macro_use]
mod vga;
#[macro_use]
mod serial;
mod acpi;
mod ahci;
mod apic;
mod smp;
mod ata;
mod debian;
mod disk;
mod usb;
mod users;
mod login;
mod usb_storage;
mod viewer;
mod usergfx;
mod programs;
mod profile;
mod calc;
mod clipboard;
mod calendar;
mod apps;
mod appstore;
mod ext4;
mod fat;
mod wallpaper;
mod jobs;
mod taskman;
mod settings;
mod desktop;
mod display;
mod editor;
mod font;
mod font_thai;
mod framebuffer;
mod files;
mod fs;
mod gdt;
mod gfx;
mod art;
mod anim;
mod letters;
mod smooth;
mod syntax;
mod theme;
mod theme_choice;
mod gpu;
mod buddy;
mod crypt;
mod luks;
mod heap;
mod image;
mod webp;
mod webp_tables;
mod http;
mod interrupts;
mod keyboard;
mod linux;
mod linux_apps;
mod mem;
mod mouse;
mod net;
mod nvme;
mod png;
mod autolock;
mod nic;
mod netsettings;
mod e1000;
mod rtl8168;
mod net_jobs;
mod downloads;
mod zip;
mod archive;
mod aac;
mod aac_tables;
mod h264;
mod h264_simd;
mod h264_tables;
mod video;
mod yuv;
mod media;
mod mp3;
mod mp4;
mod takeover;
mod update;
mod paging;
mod pci;
mod power;
mod process;
mod random;
mod rtl8139;
mod multiboot;
mod pic;
mod port;
mod ps2;
mod rtc;
mod sound;
mod audio;
mod avx;
mod bluetooth;
mod bt_crypto;
mod bt_hid;
mod bt_host;
mod bt_audio;
mod sbc;
mod compose;
mod virgl;
mod virtio;
mod virtio_gpu;
mod virtio_input;
mod vm;
mod swap;
mod hda;
mod music;
mod player;
mod storage;
mod tasks;
mod spin;
mod strbuf;
mod terminal;
mod tls;

use core::arch::global_asm;
use core::fmt::Write; // ต้อง use trait นี้ก่อน ถึงจะเรียก write!/writeln! กับ LineWriter ได้
use core::panic::PanicInfo;
use desktop::DESKTOP;
use framebuffer::Screen;
use gfx::{Rect, Rgb};
use keyboard::{Key, Keyboard};
use strbuf::StrBuf;
use mouse::{Buttons, Mouse, MouseEvent, Pointer};
use ps2::Data;
use vga::{LineWriter, Writer, WRITER};

// ดึงโค้ด assembly จาก boot.s มารวมในเคอร์เนล
global_asm!(include_str!("boot.s"), options(att_syntax));

// สี: 4 บิตบน = พื้นหลัง, 4 บิตล่าง = ตัวอักษร
const LIGHT_GREEN: u8 = 0x0A; // เขียวสว่างบนดำ
const WHITE: u8 = 0x0F; // ขาวบนดำ
const GRAY: u8 = 0x07; // เทาบนดำ (สีปกติ)
const PANIC_COLOR: u8 = 0x4F; // ขาวบนแดง
const STATUS_COLOR: u8 = 0x70; // ดำบนเทา (แถบสถานะ)

// ---------- จุดเริ่มของเคอร์เนล ----------
// boot.s ส่งพารามิเตอร์มาสองตัว: address ของข้อมูลบูต และเลขยืนยันจาก GRUB
#[no_mangle]
pub extern "C" fn kernel_main(multiboot_info: usize, magic: u32) -> ! {
    serial_println!("Hello from my Rust OS!");

    // เปิด heap ก่อนอย่างอื่น เพราะระบบไฟล์และ desktop ใช้ Vec/String
    if magic != multiboot::BOOTLOADER_MAGIC || !heap::init(multiboot_info) {
        panic!("no usable memory map from the bootloader, cannot start the heap");
    }
    let memory = heap::stats();
    serial_println!("heap: {} MB at {:#x}", memory.size >> 20, memory.start);
    serial_println!("heap: self-test {}", if heap::self_test() { "passed" } else { "FAILED" });
    heap::add_high_memory();
    if heap::size() > memory.size {
        serial_println!("heap: {} MB more above 4 GB", (heap::size() - memory.size) >> 20);
    }
    gpu::init();
    if !gpu::self_test() {
        serial_println!("gpu: self-test FAILED");
    }
    art::init();
    programs::init(multiboot_info); // ชุดโปรแกรมที่ GRUB โหลดมาให้ (programs.pak)
    serial_println!("programs: pak {} bytes", programs::pak_size());

    // USB: คีย์บอร์ด/เมาส์/แฟลชไดรฟ์ (ต้องก่อนเปิดดิสก์ เพราะไฟล์อาจเก็บอยู่ในแฟลชไดรฟ์)
    usb::init();

    takeover::init(multiboot_info);
    fs::open_disk();
    // มีรุ่นใหม่กว่าที่โหลดไว้ = ส่งเครื่องต่อให้มัน (เลือก "original version" ในเมนูบูตเพื่อข้าม)
    if !storage::is_locked() && !multiboot::has_option(multiboot_info, "original") {
        update::boot(None);
    }
    if !storage::is_locked() {
        users::prepare();
    } // โฟลเดอร์ระบบ + /etc/passwd ถ้ายังไม่มี (ดิสก์ใหม่ หรือจากรุ่นที่ยังไม่มีผู้ใช้)
    fs::sync(); // บันทึกไฟล์ตัวอย่าง (ถ้าเพิ่งสร้าง)
    // ดิสก์ FAT (USB stick, การ์ด SD ฯลฯ) ทุกอันขึ้นที่ /mnt แบบอ่านอย่างเดียว
    let disks = disk::DISKS.lock().clone();
    fat::scan(&disks);

    // ตั้งตาราง interrupt (ยังไม่เปิดรับ: เปิดหลังตั้งค่าเมาส์เสร็จใน start_interrupts)
    paging::mirror();
    gdt::init();
    interrupts::init();
    gdt::guard_boot_stacks();
    vm::init_cpu();
    avx::init_cpu(true);
    h264_simd::ON.store(avx::avx2(), core::sync::atomic::Ordering::Relaxed);
    serial_println!("cpu: AVX {}, AVX2 {}, SMAP {}", if avx::on() { "on" } else { "off" }, if avx::avx2() { "yes" } else { "no" }, if vm::smap() { "on" } else { "off" });
    pic::init();
    serial_println!("interrupts: GDT, IDT, PIC and timer ready");

    // เริ่มระบบหลายงาน: โค้ดตรงนี้กลายเป็นงาน 0 (desktop) + งาน idle
    tasks::init();
    // งานระบบ "disksync": ทุก 0.2 วินาที ถ้าไฟล์เปลี่ยนก็บันทึกลงดิสก์ (หน้าจอไม่ต้องรอดิสก์)
    tasks::spawn("disksync", false, || loop {
        fs::sync();
        tasks::sleep(20);
    });
    // งานระบบ "keeper": เก็บ RAM คืนก่อนจะหมด และดูแล swap
    tasks::spawn("keeper", false, || vm::keeper());
    // งานระบบ "net": หาการ์ดแลน ขอ IP (DHCP) แล้วคอยรับข้อมูลจากเครือข่ายไปตลอด
    tasks::spawn("net", false, net::run);
    // งานระบบ "audio": หาการ์ดเสียงแล้วคอยผสมเสียงของทุกโปรแกรมส่งให้การ์ด
    // release = ไม่มีใครรอผล: ถ้าไม่มีการ์ด งานจบแล้วหายไปจากรายการเอง
    if let Some(task) = tasks::spawn("audio", false, audio::run) {
        tasks::release(task);
    }
    if usb::has_bluetooth() {
        bluetooth::start_once();
    }
    // งาน "usb": เสียบ/ถอดอุปกรณ์ขณะเปิดเครื่อง
    if let Some(task) = tasks::spawn("usb", false, usb::watch) {
        tasks::release(task);
    }
    if let Some(task) = tasks::spawn("update", false, || {
        tasks::sleep(800);
        while storage::is_locked() {
            tasks::sleep(100); // รอผู้ใช้ปลดล็อกดิสก์ก่อน ถึงจะรู้ว่ามีรุ่นที่ต้องยืนยันไหม
        }
        update::confirm();
        alloc::string::String::new()
    }) {
        tasks::release(task);
    }
    acpi::init(multiboot_info); // วิธีปิดเครื่องของเครื่องนี้
    if let Some(task) = tasks::spawn("powerbutton", false, acpi::watch_button) {
        tasks::release(task);
    }
    // งาน "smp": ปลุกคอร์อื่นของ CPU (เลือกเมนู "one core" ตอนบูตเพื่อข้าม ถ้าเครื่องไหนมีปัญหา)
    let cores = if multiboot::has_option(multiboot_info, "cores=1") { alloc::vec::Vec::new() } else { acpi::cpus(multiboot_info) };
    serial_println!("smp: firmware lists {} core(s)", cores.len());
    if cores.len() > 1 {
        if let Some(task) = tasks::spawn("smp", false, || smp::start(cores)) {
            tasks::release(task);
        }
    }
    serial_println!("tasks: scheduler ready");

    // ---------- โหมดกราฟิก ----------
    // ถ้า GRUB เปิดโหมดกราฟิกให้ได้ ข้อมูลบูตจะมีแท็ก framebuffer
    // and_then = "ถ้ามีค่า ให้ทำขั้นต่อไป (ซึ่งอาจได้ None ก็ได้)" ต่อ Option หลายขั้นได้โดยไม่ต้องเขียน match ซ้อน
    let screen = if magic == multiboot::BOOTLOADER_MAGIC {
        multiboot::find_framebuffer(multiboot_info).and_then(|info| {
            // |info| { ... } = closure: ฟังก์ชันเล็ก ๆ ไม่มีชื่อ เขียนไว้ตรงที่ใช้เลย
            serial_println!(
                "framebuffer: {}x{} bpp {} pitch {} at {:#x}",
                info.width,
                info.height,
                info.bpp,
                info.pitch,
                info.addr
            );
            Screen::new(&info)
        })
    } else {
        serial_println!("not booted by multiboot2 (magic {:#x})", magic);
        None
    };

    if let Some(screen) = display::start(screen) {
        vga::disable_text_mode(); // จอเป็นกราฟิกแล้ว ข้อความแบบเก่าออกได้แค่ serial
        run_desktop(screen); // ไม่กลับมาอีก
    }
    serial_println!("graphics: not available, using VGA text mode");

    // ---------- โหมดข้อความ (ใช้เมื่อเปิดโหมดกราฟิกไม่ได้) ----------
    // { ... } = บล็อก: guard จาก lock() อยู่ได้แค่ในบล็อกนี้ พอออกจากบล็อกก็ปลดล็อกให้เอง
    {
        let mut screen = WRITER.lock();
        screen.set_top(1); // แถว 0 เก็บไว้เป็นแถบสถานะเมาส์ ไม่ให้ข้อความเลื่อนทับ
        screen.clear();
    }
    // วาดแถบสถานะทันที ทับข้อความของ BIOS ที่ค้างอยู่ในแถว 0 (clear ไม่แตะแถวนี้แล้ว)
    let mut pointer = Pointer::new();
    let mut buttons = Buttons { left: false, right: false, middle: false };
    draw_status(&pointer, buttons);

    print_banner();

    let mouse_ok = ps2::init_mouse();
    vga::set_color(GRAY);
    if mouse_ok {
        println!("PS/2 mouse enabled. Move it, click it, or type something:");
        serial_println!("mouse: enabled");
    } else {
        println!("No PS/2 mouse found. Type something:");
        serial_println!("mouse: not found");
    }
    vga::set_color(WHITE);
    print!("> ");

    start_interrupts(mouse_ok);

    let mut keyboard = Keyboard::new();
    let mut mouse = Mouse::new();
    if mouse_ok {
        pointer.show();
    }

    // วนรับข้อมูลจากชิป PS/2 ไปเรื่อย ๆ (polling) ข้อมูลอาจมาจากคีย์บอร์ดหรือเมาส์ก็ได้
    loop {
        // match กับ enum: แยกทำงานตามว่าข้อมูลเป็นแบบไหน และดึงไบต์ข้างในออกมาเป็นตัวแปร
        match ps2::poll() {
            Some(Data::Keyboard(scancode)) => {
                // โหมดข้อความรับแค่ตัวอักษร แป้นพิเศษ (ลูกศร ฯลฯ) ไม่สนใจ
                if let Some(Key::Char(c)) = keyboard.handle_scancode(scancode) {
                    pointer.hide(); // ซ่อนตัวชี้ก่อนเขียน เผื่อข้อความเลื่อนจอ
                    print!("{}", c);
                    if c == '\n' {
                        print!("> "); // ขึ้นบรรทัดใหม่แล้วแสดง prompt อีกครั้ง
                    }
                    if mouse_ok {
                        pointer.show();
                    }
                    // ส่งตัวที่พิมพ์ออก serial ด้วย ไว้ให้เครื่องมือทดสอบตรวจได้
                    serial_print!("{}", c);
                }
            }
            Some(Data::Mouse(byte)) => {
                if let Some(event) = mouse.handle_byte(byte) {
                    handle_mouse(&mut pointer, &mut buttons, event);
                }
            }
            // ยังไม่มีอะไรมา: ให้ CPU หลับจนกว่า interrupt จะปลุก (คีย์บอร์ด เมาส์ หรือ timer)
            None => tasks::wait_for_work(ps2::has_data),
        }
    }
}

// ---------- desktop แบบกราฟิก ----------
// -> ! = ฟังก์ชันนี้ไม่มีวันจบ (วนรับเหตุการณ์ไปตลอด)
fn run_desktop(mut screen: Screen) -> ! {
    virtio_input::init();
    let mouse_ok = ps2::init_mouse();
    serial_println!(
        "mouse: {}",
        if !mouse_ok { "not found" } else if mouse::has_wheel() { "enabled, with wheel" } else { "enabled (no wheel)" }
    );
    start_interrupts(mouse_ok);

    let mut keyboard = Keyboard::new();
    let mut mouse = Mouse::new();
    // ถือกุญแจ DESKTOP ไว้ตลอด เพราะมีแค่ loop นี้ที่ใช้ (interrupt handler ไม่แตะ DESKTOP)
    let mut desktop = DESKTOP.lock();
    desktop.init(screen.width(), screen.height());
    desktop.present(&screen);
    serial_println!("graphics: desktop ready");

    let mut last_clock_check = 0;
    let mut usb_input = alloc::vec::Vec::new();
    loop {
        takeover::poll();
        desktop.mark_foreground();
        // รับทุกอย่างที่รออยู่ในคิวให้หมดก่อน แล้วค่อยวาดครั้งเดียว
        while let Some(data) = ps2::poll() {
            match data {
                Data::Keyboard(scancode) => {
                    let key = keyboard.handle_scancode(scancode);
                    desktop.raw_key(keyboard.take_raw(), key);
                    if let Some(key) = key {
                        desktop.key(key);
                        if let Key::Char(c) = key {
                            serial_print!("{}", c);
                        }
                    }
                }
                Data::Mouse(byte) => {
                    if let Some(event) = mouse.handle_byte(byte) {
                        desktop.mouse(&event);
                    }
                }
            }
        }

        // คีย์บอร์ด/เมาส์ USB: แปลงเป็นรหัสแบบ PS/2 แล้ว ใช้ทางเดียวกับข้างบน
        usb_input.clear();
        usb::poll(&mut usb_input);
        for input in usb_input.drain(..) {
            match input {
                usb::Input::Scancode(scancode) => {
                    let key = keyboard.handle_scancode(scancode);
                    desktop.raw_key(keyboard.take_raw(), key);
                    if let Some(key) = key {
                        desktop.key(key);
                    }
                }
                usb::Input::Mouse(event) => desktop.mouse(&event),
            }
        }

        // เมาส์ของเครื่องเสมือนที่บอกตำแหน่งตรง ๆ
        virtio_input::poll(|monitor, x, y, wheel, buttons| desktop.mouse_at(monitor, x, y, wheel, buttons));

        // ดูนาฬิกา 10 ครั้งต่อวินาที (วัดจากจำนวน timer interrupt ไม่ใช่นับรอบ loop แล้ว)
        let now = pic::ticks();
        if now - last_clock_check >= pic::TIMER_HZ / 10 {
            last_clock_check = now;
            desktop.tick();
            display::watch();
            compose::watch();
        }

        // ให้แอปที่เคลื่อนไหวเอง (นาฬิกา กราฟ) ขยับตามเวลา
        desktop.animate(now);

        // มีคนเลือกความละเอียดใหม่ (Settings > Display หรือค่าที่จำไว้ตอนล็อกอิน) หรือเสียบ/ถอดจอ
        if let Some((new_screen, layout)) = display::update(&screen) {
            screen = new_screen;
            desktop.screen_resized(layout);
        }
        desktop.present(&screen);
        if let Some(area) = desktop.take_shot() {
            let area = area.intersect(screen.bounds());
            let picture = screen.picture(area);
            desktop.save_shot(picture, area);
        }

        // ไม่มีงานแล้ว: หลับจนกว่าจะมี interrupt (timer ปลุกอย่างช้า 1/100 วินาที)
        tasks::wait_for_work(ps2::has_data);
    }
}

// เปิด IRQ ของ PS/2 แล้วเปิดรับ interrupt ของ CPU
// ต้องทำหลัง init_mouse() เพราะช่วงตั้งค่าเมาส์เราอ่านคำตอบจากชิปเองแบบ polling
fn start_interrupts(mouse_ok: bool) {
    ps2::enable_irqs(mouse_ok);
    interrupts::enable();
    serial_println!("interrupts: enabled");
}

// ฟังก์ชันอื่นนอก kernel_main ก็เขียนจอได้แล้ว เพราะ println! ใช้ WRITER ตัวกลาง
fn print_banner() {
    vga::set_color(LIGHT_GREEN);
    println!("Hello from my Rust OS!");
    vga::set_color(WHITE);
    println!("Kernel booted in 64-bit mode.");
}

// ขยับตัวชี้ อัปเดตแถบสถานะ และส่งข้อความออก serial เมื่อสถานะปุ่มเปลี่ยน
// &mut = ยืมตัวแปรของ kernel_main มาแก้ไข (ไม่ได้ก๊อปมา แก้แล้วของเดิมเปลี่ยนด้วย)
fn handle_mouse(pointer: &mut Pointer, buttons: &mut Buttons, event: MouseEvent) {
    pointer.hide();
    pointer.move_by(event.dx, event.dy);
    draw_status(pointer, event.buttons);
    pointer.show();

    if event.buttons != *buttons {
        // *buttons = ค่าที่ตัวยืมชี้อยู่ (ต้องใส่ * เพื่อเข้าถึงตัวค่าจริง)
        serial_println!(
            "mouse: col {} row {} buttons {}",
            pointer.col(),
            pointer.row(),
            button_text(event.buttons)
        );
        *buttons = event.buttons;
    }
}

// วาดแถบสถานะที่แถว 0: ตำแหน่งตัวชี้และปุ่มที่กดอยู่
fn draw_status(pointer: &Pointer, buttons: Buttons) {
    let mut bar = LineWriter::new(0, STATUS_COLOR);
    let _ = write!(
        bar,
        " Mouse  col {:2}  row {:2}  buttons [{}]",
        pointer.col(),
        pointer.row(),
        button_text(buttons)
    );
    bar.finish();
}

// &'static str = ข้อความที่ฝังอยู่ในตัวโปรแกรม มีอยู่ตลอดอายุโปรแกรม
// (เลือกจาก 8 แบบที่เขียนไว้ล่วงหน้า เพราะเรายังไม่มีหน่วยความจำแบบ heap ไว้ต่อข้อความ)
fn button_text(b: Buttons) -> &'static str {
    // match กับ tuple (สามค่ารวมกัน) ทีเดียวครบทุกกรณี
    match (b.left, b.middle, b.right) {
        (false, false, false) => "- - -",
        (true, false, false) => "L - -",
        (false, true, false) => "- M -",
        (false, false, true) => "- - R",
        (true, true, false) => "L M -",
        (true, false, true) => "L - R",
        (false, true, true) => "- M R",
        (true, true, true) => "L M R",
    }
}

// ถ้าเกิดข้อผิดพลาดร้ายแรง (panic) มาที่นี่ แสดงข้อความสีแดงแล้วหยุด
// พิมพ์ info ออกมาด้วย ว่า panic ที่ไฟล์ไหน บรรทัดไหน เพราะอะไร ทั้งบนจอและออก serial
// จงใจสร้าง Writer ใหม่ ไม่ใช้ WRITER ตัวกลาง เพราะถ้า panic เกิดตอนที่ WRITER ถูกล็อกอยู่
// การเรียก lock() อีกครั้งจะวนรอตลอดไป (deadlock) และจะไม่เห็นข้อความ panic เลย
// ถ้าอยู่ในโหมดกราฟิก วาดกล่องแดงพร้อมข้อความลงจอจริงตรง ๆ ด้วย
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // ปิด interrupt ก่อน ไม่ให้ timer/คีย์บอร์ดเข้ามาขัดระหว่างแสดงข้อความ
    // panic ในงานเบื้องหลัง: ปิดแค่งานนั้น (ฟังก์ชันนี้ไม่กลับมาถ้าเป็นงานแบบนั้น)
    // พิมพ์ก่อนเสมอ: งานที่ถูกปิดแบบนี้อาจถือกุญแจค้างไว้ แล้วคนอื่นค้างตามโดยไม่รู้ว่าเพราะอะไร
    serial_println!("panic: {}, called from:", info);
    let rsp: u64;
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack, preserves_flags)) };
    interrupts::trace_stack(rsp & !7);
    tasks::crash_from_panic(format_args!("panic: {}", info.message()));
    unsafe { core::arch::asm!("cli", options(nomem, nostack)) };
    apic::halt_others(); // คอร์อื่นหยุดด้วย ไม่งั้นเขียนทับข้อความบนจอ และทำงานต่อด้วยข้อมูลที่อาจเสียแล้ว
    serial_println!("KERNEL PANIC: {}", info);
    if let Some((free, largest)) = heap::try_free() {
        serial_println!("heap: {} KB free, largest piece {} KB", free >> 10, largest >> 10); // ว่างเยอะแต่ก้อนใหญ่สุดเล็ก = RAM แตกเป็นเศษ
    }
    if let Some(screen) = framebuffer::panic_screen() {
        let mut message: StrBuf<512> = StrBuf::new();
        let _ = write!(message, "{}", info);
        let mut canvas = screen.front();
        let width = screen.width() as i32 - 80;
        canvas.fill_rect(Rect::new(40, 40, width, 160), Rgb(170, 30, 30));
        canvas.draw_text_mono(56, 52, "KERNEL PANIC - the system has stopped", Rgb(255, 255, 255));
        // ตัดข้อความเป็นบรรทัดตามความกว้างกล่อง
        let per_line = ((width - 32) / 8) as usize;
        let mut y = 80;
        for line in message.as_str().lines() {
            let mut rest = line;
            while !rest.is_empty() && y < 190 {
                let cut = rest.len().min(per_line);
                let cut = (0..=cut).rev().find(|&i| rest.is_char_boundary(i)).unwrap_or(0);
                canvas.draw_text_mono(56, y, &rest[..cut], Rgb(255, 230, 230));
                rest = &rest[cut..];
                y += 18;
            }
        }
    }
    let mut screen = Writer::new(PANIC_COLOR);
    // let _ = ... = ไม่สนผลลัพธ์ (ใน panic ไม่ควรเรียก unwrap ซ้อนเข้าไปอีก)
    let _ = writeln!(screen, "KERNEL PANIC: {}", info);
    // หยุด CPU ถาวร (interrupt ปิดอยู่ hlt จึงไม่ถูกปลุก) ไม่กิน CPU เหมือน loop {} เปล่า
    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)) };
    }
}

// core ที่คอมไพล์มาสำเร็จรูปอ้างถึงฟังก์ชันนี้ไว้ ใช้ตอน "คลาย stack" (unwind) หลัง panic
// แต่เราตั้ง panic = "abort" ไว้ใน Cargo.toml มันจึงไม่มีวันถูกเรียก ใส่ตัวเปล่าไว้ให้ลิงก์ผ่าน
#[no_mangle]
pub extern "C" fn rust_eh_personality() {}

// เหตุผลเดียวกัน: ไลบรารี alloc สำเร็จรูปอ้างถึงฟังก์ชัน "คลาย stack ต่อ" นี้ แต่ไม่มีวันถูกเรียก (panic = abort)
#[no_mangle]
pub extern "C" fn _Unwind_Resume() -> ! {
    loop {}
}
