// dock.rs — Dock ของผู้ใช้แต่ละคน: ปักแอปอะไรไว้ เรียงยังไง (เก็บใน dock.cfg ในบ้านของเขา)
//
// แนวคิด:
// - จำแอปเป็น "ชื่อ" ไม่ใช่เลขลำดับ เพราะเลขของแอปที่ติดตั้งเปลี่ยนได้ทุกครั้งที่เปิดเครื่อง
//     files               แอปที่มากับ OS
//     app:calculator      แอปจาก App Store ของเรา
//     linux:brave-browser โปรแกรม Linux (= ชื่อไฟล์ .desktop ของมัน)
// - ไฟล์มีบรรทัดสองแบบ เรียงตามที่เห็นบน Dock
//     pin NAME   อยู่ใน Dock
//     seen NAME  เคยใส่ให้แล้วตอนติดตั้ง แต่ผู้ใช้เอาออก: ห้ามใส่กลับเอง
// - แอปที่ถูกถอนการติดตั้งยังอยู่ในรายการ แค่ไม่แสดง ลงใหม่เมื่อไรก็กลับมาที่เดิม
//
// ไฟล์นี้รู้จักแค่รายชื่อ เรื่องวาดและลากอยู่ใน desktop.rs

use alloc::string::String;
use alloc::vec::Vec;

const FILE: &str = "dock.cfg";
const DEFAULT: [&str; 7] = ["files", "terminal", "netsurf", "editor", "store", "tasks", "settings"];
const MOST: usize = 200; // บรรทัดที่ยอมอ่าน (ไฟล์อยู่ในบ้านของผู้ใช้ เขียนอะไรลงไปก็ได้)

pub struct Dock {
    pins: Vec<String>, // จากซ้ายไปขวา
    seen: Vec<String>,
}

impl Dock {
    pub const fn new() -> Dock {
        Dock { pins: Vec::new(), seen: Vec::new() }
    }

    // ยังไม่มีไฟล์ = ผู้ใช้ไม่เคยจัด ได้ชุดที่มากับ OS (ไฟล์ว่าง = จัดแล้ว เอาออกหมด)
    pub fn load() -> Dock {
        let path = crate::fs::join(&crate::users::home(), FILE);
        let data = crate::fs::FS.lock().read(&path);
        let mut dock = Dock::new();
        let Ok(data) = data else {
            dock.pins = DEFAULT.iter().map(|name| String::from(*name)).collect();
            return dock;
        };
        for line in String::from_utf8_lossy(&data).lines().take(MOST) {
            let Some((word, name)) = line.split_once(' ') else { continue };
            let name = String::from(name.trim());
            if name.is_empty() || dock.knows(&name) {
                continue;
            }
            match word {
                "pin" => dock.pins.push(name),
                "seen" => dock.seen.push(name),
                _ => {}
            }
        }
        dock
    }

    fn save(&self) {
        let mut text = String::new();
        for (word, names) in [("pin ", &self.pins), ("seen ", &self.seen)] {
            for name in names {
                text.push_str(word);
                text.push_str(name);
                text.push('\n');
            }
        }
        let path = crate::fs::join(&crate::users::home(), FILE);
        let _ = crate::fs::FS.lock().write(&path, text.as_bytes(), false);
    }

    fn knows(&self, name: &str) -> bool {
        self.pins.iter().chain(&self.seen).any(|n| n == name)
    }

    pub fn pins(&self) -> &[String] {
        &self.pins
    }

    // ปักไว้หน้าตัวที่ชื่อ before (None = ท้ายสุด) อยู่แล้ว = ย้ายที่
    pub fn put(&mut self, name: &str, before: Option<&str>) {
        self.pins.retain(|n| n != name);
        self.seen.retain(|n| n != name);
        let at = before.and_then(|b| self.pins.iter().position(|n| n == b)).unwrap_or(self.pins.len());
        self.pins.insert(at, String::from(name));
        self.save();
    }

    pub fn take_out(&mut self, name: &str) {
        self.pins.retain(|n| n != name);
        if !self.knows(name) {
            self.seen.push(String::from(name));
        }
        self.save();
    }

    // แอปที่ติดตั้งอยู่ตอนนี้: ตัวที่ไม่เคยเห็นได้ที่ท้าย Dock
    pub fn welcome(&mut self, installed: &[String]) {
        let new: Vec<String> = installed.iter().filter(|name| !self.knows(name)).cloned().collect();
        if !new.is_empty() {
            self.pins.extend(new);
            self.save();
        }
    }
}
