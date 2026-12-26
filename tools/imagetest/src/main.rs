// ทดสอบ src/image.rs บน Windows
// imagetest speed FILES... (เวลา + ค่าเฉลี่ยสี) | compare A B (รูปเดียวกันคนละชนิดไฟล์ต่างกันเท่าไร) | fit | fuzz จำนวน FILES...
extern crate alloc;
#[path = "../../../src/image.rs"]
#[allow(dead_code)]
mod image;
#[path = "../../../src/webp.rs"]
mod webp;
#[path = "../../../src/webp_tables.rs"]
mod webp_tables;

const GB: usize = 1 << 30;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let read = |f: &String| std::fs::read(f).unwrap();
    match a[1].as_str() {
        "speed" => {
            for f in &a[2..] {
                let (d, t) = (read(f), std::time::Instant::now());
                match image::decode_large(&d, 2 * GB) {
                    Ok(p) => {
                        let decode = t.elapsed().as_secs_f64() * 1000.0;
                        let (w, h, t) = (p.width, p.height, std::time::Instant::now());
                        let small = image::fit(p, 1920, 1080, false);
                        assert_eq!(small.pixels.len(), 1920 * 1080);
                        println!("{f}: {w}x{h} decode {decode:.0} ms, fit {:.0} ms, web limit: {}", t.elapsed().as_secs_f64() * 1000.0, image::decode(&d).map_or_else(|e| e, |_| "ok"));
                    }
                    Err(e) => println!("{f}: {e}"),
                }
            }
        }
        "compare" => {
            let (p, q) = (image::decode_large(&read(&a[2]), 2 * GB).unwrap(), image::decode_large(&read(&a[3]), 2 * GB).unwrap());
            assert_eq!((p.width, p.height), (q.width, q.height));
            let gaps = p.pixels.iter().zip(&q.pixels).flat_map(|(p, q)| [16, 8, 0].map(|s| (p >> s & 255).abs_diff(q >> s & 255)));
            let (most, sum) = gaps.fold((0, 0u64), |m, g| (m.0.max(g), m.1 + g as u64));
            println!("largest difference {most}, average {:.3}", sum as f64 / (p.pixels.len() * 3) as f64);
        }
        // ภาพสีเดียวต้องได้สีเดิม, ไล่สีต้องยังไล่เรียง, ขอบต้องอยู่ถูกที่ ทุกขนาดและทุกสัดส่วน
        "fit" => {
            let mut count = 0;
            for (w, h) in [(1, 1), (2, 3), (640, 480), (1920, 1080), (1000, 3000), (3840, 2160), (5000, 100)] {
                for (dw, dh) in [(1, 1), (64, 36), (1024, 768), (1920, 1080), (1080, 1920)] {
                    let flat = || image::Image { width: w, height: h, pixels: vec![0x336699; w * h] };
                    let p = image::fit(flat(), dw, dh, false);
                    assert!(p.pixels.len() == dw * dh && p.pixels.iter().all(|&p| p == 0x336699), "{w}x{h} -> {dw}x{dh}");
                    let p = image::fit(flat(), dw, dh, true);
                    assert!(p.pixels.len() == dw * dh && p.pixels.iter().all(|&p| p == 0x336699 || p == 0x112233), "{w}x{h} -> {dw}x{dh} whole");
                    let middle = (0..dh).filter(|y| p.pixels[y * dw + dw / 2] == 0x336699).count(); // ภาพอยู่กลางกรอบ ขอบบนล่างต่างกันไม่เกินแถวเดียว
                    let above = (0..dh).take_while(|y| p.pixels[y * dw + dw / 2] != 0x336699).count();
                    assert!(middle > 0 && (dh - middle - above).abs_diff(above) <= 1, "{w}x{h} -> {dw}x{dh} centre");
                    let ramp = image::Image { width: w, height: h, pixels: (0..w * h).map(|i| (i % w * 255 / w) as u32).collect() };
                    let p = image::fit(ramp, dw, dh, false);
                    assert!(p.pixels.chunks_exact(dw).all(|r| r.is_sorted()), "{w}x{h} -> {dw}x{dh} ramp");
                    count += 3;
                }
            }
            println!("{count} sizes right");
        }
        _ => {
            // แก้ไฟล์มั่ว ๆ: ต้องไม่ panic และไม่จองเกินที่บอก
            let mut seed = 1u64;
            let mut next = |n: usize| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                (seed % n as u64) as usize
            };
            let files: Vec<Vec<u8>> = a[3..].iter().map(read).collect();
            let (mut fine, count) = (0, a[2].parse::<usize>().unwrap());
            for _ in 0..count {
                let mut d = files[next(files.len())].clone();
                for _ in 0..1 + next(6) {
                    let reach = if next(2) == 0 { d.len().min(700) } else { d.len() };
                    let i = next(reach);
                    d[i] = if next(3) == 0 { next(256) as u8 } else { d[i] ^ 1 << next(8) };
                }
                if next(5) == 0 {
                    d.truncate(next(d.len()) + 1);
                }
                fine += image::decode_large(&d, 16 << 20).is_ok_and(|p| p.pixels.len() == p.width * p.height && p.pixels.len() <= 1 << 20) as usize;
            }
            println!("{count} files, {fine} still gave a picture");
        }
    }
}
