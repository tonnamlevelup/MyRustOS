// appstore.rs — หน้าต่าง App Store: การ์ดแอปบนพื้นมืด ค้นหา กรอง ติดตั้ง อัปเดต ลบ
//
// แนวคิด:
// - หน้าจอนี้ไม่โหลดอะไรเอง ทุกอย่างที่ใช้เน็ตทำในงานเบื้องหลัง "appstore" (apps.rs) แล้วมารับผลใน update()
//   ระหว่างโหลดจึงเลื่อน ค้นหา หรือเปิดแอปอื่นได้ตามปกติ
// - ตำแหน่งปุ่มทุกปุ่มคำนวณที่ buttons() ที่เดียว ใช้ทั้งตอนวาดและตอนคลิก จึงไม่มีทางไม่ตรงกัน

use crate::apps::{self, AppInfo};
use crate::gfx::{text_width, Canvas, Rect, Rgb};
use crate::theme::Tone;
use crate::keyboard::Key;
use crate::netsettings::size;
use crate::spin::SpinLock;
use crate::tasks;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

pub const PIXEL_WIDTH: i32 = 940;
pub const PIXEL_HEIGHT: i32 = 580;

const TOP_H: i32 = 50;
const TOOLS_H: i32 = 56;
const FOOT_H: i32 = 26;
const MARGIN: i32 = 20;
const GAP: i32 = 14;
const CARD_MIN: i32 = 286;
const CARD_H: i32 = 158;
const ROW_H: i32 = 68; // แบบรายการ

const PAGE: Tone = Tone(Rgb(13, 14, 18), Rgb(245, 245, 248));
const CARD: Tone = Tone(Rgb(19, 21, 26), Rgb(255, 255, 255));
const PANEL: Tone = Tone(Rgb(30, 33, 42), Rgb(230, 231, 238));
const EDGE: Tone = Tone(Rgb(48, 52, 64), Rgb(206, 208, 218));
const TEXT: Tone = Tone(Rgb(240, 241, 246), Rgb(26, 27, 34));
const DIM: Tone = Tone(Rgb(150, 154, 168), Rgb(98, 102, 116));
const ACCENT: Rgb = Rgb(104, 108, 250);
const BAD: Tone = Tone(Rgb(255, 130, 120), Rgb(200, 40, 30));

// id ของรายการที่มาจากคลังของ Debian/ผู้ผลิต ขึ้นต้นด้วยคำนี้ (linux_apps::OFFERS)
pub const DEBIAN: &str = "debian:";

pub enum Action {
    Terminal(String), // ให้ผู้ใช้เห็นและใส่รหัสผ่านเองใน Terminal
    Open(String),
    Remove(String),
    Toast(String),
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    All,
    Installed,
    Updates,
}

const TABS: [(Tab, &str); 3] = [(Tab::All, "All apps"), (Tab::Installed, "Installed"), (Tab::Updates, "Updates")];

// ทุกอย่างที่กดได้ (ตัวเลข = ลำดับการ์ดที่แสดงอยู่)
#[derive(Clone, Copy, PartialEq)]
enum Button {
    Tab(Tab),
    Search,
    UpdateAll,
    Refresh,
    Layout,
    Main(usize),   // Install / Open
    Update(usize),
    More(usize),   // ...
    Remove(usize), // ในเมนู ...
}

type Answer<T> = Arc<SpinLock<Option<Result<T, String>>>>;

pub struct Store {
    catalog: Vec<AppInfo>,
    installed: Vec<AppInfo>,
    loading: Option<Answer<Vec<AppInfo>>>,
    jobs: Vec<(String, Answer<()>)>, // แอปที่กำลังติดตั้ง
    status: Result<String, String>,  // แถบล่าง (Err = สีแดง)
    tab: Tab,
    search: String,
    list: bool,
    scroll: i32, // พิกเซล
    menu: Option<String>, // เปิดเมนู ... ของแอปนี้
    width: i32,
    height: i32,
}

impl Store {
    pub fn new(search: &str) -> Store {
        let mut s = Store {
            catalog: Vec::new(),
            installed: Self::on_disk(),
            loading: None,
            jobs: Vec::new(),
            status: Ok(String::new()),
            tab: Tab::All,
            search: String::from(search),
            list: false,
            scroll: 0,
            menu: None,
            width: PIXEL_WIDTH,
            height: PIXEL_HEIGHT,
        };
        s.refresh();
        s
    }

    // แอปของเรา + โปรแกรม Linux ในรายการแนะนำที่ติดตั้งไว้แล้ว
    fn on_disk() -> Vec<AppInfo> {
        let linux = crate::linux_apps::OFFERS.iter().filter(|o| o.is_installed()).map(AppInfo::from_offer);
        apps::installed().into_iter().chain(linux).collect()
    }

    pub fn show(&mut self, search: &str) {
        self.search = String::from(search);
        self.tab = Tab::All;
        self.scroll = 0;
    }

    pub fn resize(&mut self, w: i32, h: i32) {
        self.width = w;
        self.height = h;
        self.clamp_scroll();
    }

    // ไฟล์ในระบบเปลี่ยน (desktop เรียก)
    pub fn files_changed(&mut self) {
        self.installed = Self::on_disk();
        self.clamp_scroll();
    }

    // งานเบื้องหลังที่ใส่ผลลงช่องให้
    fn spawn<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Option<Answer<T>> {
        let answer: Answer<T> = Arc::new(SpinLock::new(None));
        let result = answer.clone();
        let task = tasks::spawn("appstore", true, move || {
            tasks::set_nice(0, 5);
            let outcome = work();
            *result.lock() = Some(outcome);
            String::new()
        })?;
        tasks::release(task);
        Some(answer)
    }

    fn refresh(&mut self) {
        if self.loading.is_none() {
            self.loading = Self::spawn(apps::catalog);
            self.status = Ok(String::from("Checking the store..."));
        }
    }

    fn install(&mut self, app: AppInfo) {
        if self.jobs.iter().any(|(id, _)| *id == app.id) {
            return;
        }
        let id = app.id.clone();
        match Self::spawn(move || apps::install(&app)) {
            Some(answer) => self.jobs.push((id, answer)),
            None => self.status = Err(String::from("Too many tasks running, try again")),
        }
    }

    // เรียกทุกรอบ: (ต้องวาดใหม่, ข้อความแจ้งเตือน)
    pub fn update(&mut self) -> (bool, Option<String>) {
        let mut changed = false;
        let mut news = None;
        let list = self.loading.as_ref().and_then(|a| a.lock().take());
        if let Some(result) = list {
            self.loading = None;
            changed = true;
            self.status = match result {
                Ok(list) => {
                    let ours = list.len();
                    self.catalog = list.into_iter().chain(crate::linux_apps::OFFERS.iter().map(AppInfo::from_offer)).collect();
                    Ok(format!("CHECKED JUST NOW - {} APPS - SIGNATURE OK - {} LINUX APPS FROM THEIR MAKERS", ours, self.catalog.len() - ours))
                }
                Err(why) => Err(why),
            };
            self.clamp_scroll();
        }
        let mut i = 0;
        while i < self.jobs.len() {
            let done = self.jobs[i].1.lock().take();
            let Some(result) = done else {
                i += 1;
                continue;
            };
            let (id, _) = self.jobs.remove(i);
            let name = self.catalog.iter().find(|a| a.id == id).map_or(id, |a| a.name.clone());
            changed = true;
            self.installed = Self::on_disk();
            match result {
                Ok(()) => news = Some(format!("{} is installed", name)),
                Err(why) => self.status = Err(format!("{}: {}", name, why)),
            }
        }
        (changed, news)
    }

    // ---------- แอปที่แสดง ----------

    fn installed_version(&self, id: &str) -> Option<&str> {
        self.installed.iter().find(|a| a.id == id).map(|a| a.version.as_str())
    }

    fn update_for(&self, app: &AppInfo) -> bool {
        self.installed_version(&app.id).map_or(false, |v| apps::newer(&app.version, v))
    }

    fn shown(&self) -> Vec<&AppInfo> {
        // แอปที่ติดตั้งไว้แต่ไม่อยู่ในคลัง (หรือยังไม่ได้ต่อเน็ต) ก็ต้องเห็นและเปิดได้
        let extra = self.installed.iter().filter(|a| !self.catalog.iter().any(|c| c.id == a.id));
        let word = self.search.to_lowercase();
        self.catalog
            .iter()
            .chain(extra)
            .filter(|a| match self.tab {
                Tab::All => true,
                Tab::Installed => self.installed_version(&a.id).is_some(),
                Tab::Updates => self.update_for(a),
            })
            .filter(|a| a.name.to_lowercase().contains(&word) || a.about.to_lowercase().contains(&word))
            .collect()
    }

    // ---------- ตำแหน่ง (นับจากมุมแอป) ----------

    fn view(&self) -> Rect {
        Rect::new(0, TOP_H + TOOLS_H, self.width, self.height - TOP_H - TOOLS_H - FOOT_H)
    }

    fn columns(&self) -> i32 {
        if self.list { 1 } else { ((self.width - 2 * MARGIN + GAP) / (CARD_MIN + GAP)).max(1) }
    }

    fn step(&self) -> i32 {
        if self.list { ROW_H + 8 } else { CARD_H + GAP }
    }

    fn card(&self, i: usize) -> Rect {
        let n = self.columns();
        let w = (self.width - 2 * MARGIN - (n - 1) * GAP) / n;
        let (col, row) = (i as i32 % n, i as i32 / n);
        Rect::new(MARGIN + col * (w + GAP), self.view().y + row * self.step() - self.scroll, w, if self.list { ROW_H } else { CARD_H })
    }

    fn clamp_scroll(&mut self) {
        let rows = (self.shown().len() as i32 + self.columns() - 1) / self.columns();
        self.scroll = self.scroll.min(rows * self.step() - self.view().h).max(0);
    }

    fn search_rect(&self) -> Rect {
        let w = (self.width - 420).clamp(180, 380);
        Rect::new((self.width - w) / 2, 11, w, 28)
    }

    fn more_rect(&self, card: Rect) -> Rect {
        if self.list { Rect::new(card.right() - 40, card.y + 20, 28, 28) } else { Rect::new(card.right() - 38, card.y + 10, 28, 24) }
    }

    // ปุ่มทั้งหมดที่เห็นอยู่ ตัวท้าย = อยู่บนสุด
    fn buttons(&self) -> Vec<(Button, Rect)> {
        let y = TOP_H + 14;
        let mut out = alloc::vec![(Button::Search, self.search_rect())];
        let mut x = MARGIN;
        for (tab, name) in TABS {
            let w = text_width(name) + 28;
            out.push((Button::Tab(tab), Rect::new(x, y, w, 30)));
            x += w;
        }
        out.push((Button::Layout, Rect::new(self.width - MARGIN - 32, y, 32, 30)));
        out.push((Button::Refresh, Rect::new(self.width - MARGIN - 74, y, 32, 30)));
        out.push((Button::UpdateAll, Rect::new(self.width - MARGIN - 176, y, 102, 30)));
        let view = self.view();
        let mut popup = None;
        for (i, app) in self.shown().iter().enumerate() {
            let card = self.card(i);
            if card.intersect(view).is_empty() {
                continue;
            }
            let has = self.installed_version(&app.id).is_some();
            let two = has && self.update_for(app);
            let row = if self.list {
                Rect::new(card.right() - 48 - 250, card.y + 18, 250, 32)
            } else {
                Rect::new(card.x + 14, card.bottom() - 46, card.w - 28, 32)
            };
            if two {
                let half = (row.w - 8) / 2;
                out.push((Button::Main(i), Rect::new(row.x, row.y, half, row.h)));
                out.push((Button::Update(i), Rect::new(row.x + half + 8, row.y, half, row.h)));
            } else {
                out.push((Button::Main(i), row));
            }
            if has {
                let more = self.more_rect(card);
                out.push((Button::More(i), more));
                if self.menu.as_deref() == Some(app.id.as_str()) {
                    popup = Some((Button::Remove(i), Rect::new(more.right() - 130, more.bottom() + 4, 130, 32)));
                }
            }
        }
        out.extend(popup);
        out
    }

    // ---------- เมาส์และแป้นพิมพ์ ----------

    pub fn click(&mut self, x: i32, y: i32) -> Option<Action> {
        let view = self.view();
        let hit = self.buttons().into_iter().rev().find(|(b, r)| {
            // ปุ่มบนการ์ดที่เลื่อนไปอยู่ใต้แถบบน/ล่าง กดไม่ได้
            let on_card = matches!(b, Button::Main(_) | Button::Update(_) | Button::More(_) | Button::Remove(_));
            r.contains(x, y) && (!on_card || view.contains(x, y))
        });
        let menu = self.menu.take(); // คลิกที่ไหนก็ปิดเมนู
        let button = hit?.0;
        let app = |i: usize| self.shown().get(i).map(|a| (*a).clone());
        match button {
            Button::Search => {}
            Button::Tab(tab) => {
                self.tab = tab;
                self.scroll = 0;
            }
            Button::Layout => {
                self.list = !self.list;
                self.scroll = 0;
            }
            Button::Refresh => self.refresh(),
            Button::UpdateAll => {
                let all: Vec<AppInfo> = self.catalog.iter().filter(|a| self.update_for(a)).cloned().collect();
                if all.is_empty() {
                    return Some(Action::Toast(String::from("Every app is up to date")));
                }
                for a in all {
                    self.install(a);
                }
            }
            Button::Main(i) => {
                let app = app(i)?;
                if self.installed_version(&app.id).is_some() {
                    return Some(Action::Open(app.id));
                }
                if let Some(o) = crate::linux_apps::OFFERS.iter().find(|o| app.id.strip_prefix(DEBIAN) == Some(o.package)) {
                    return Some(Action::Terminal(format!("sudo debian get {}", o.apt_name())));
                }
                self.install(app);
            }
            Button::Update(i) => {
                let app = app(i)?;
                self.install(app);
            }
            Button::More(i) => {
                let id = app(i)?.id;
                self.menu = if menu.as_ref() == Some(&id) { None } else { Some(id) };
            }
            Button::Remove(i) => {
                let id = app(i)?.id;
                return Some(match crate::linux_apps::OFFERS.iter().find(|o| id.strip_prefix(DEBIAN) == Some(o.package)) {
                    Some(o) => Action::Terminal(format!("sudo debian apt-get remove {}", o.apt_name())),
                    None => Action::Remove(id),
                });
            }
        }
        None
    }

    pub fn key(&mut self, key: Key) {
        self.menu = None;
        match key {
            Key::Escape => self.search.clear(),
            Key::Char('\u{8}') => {
                self.search.pop();
            }
            Key::Char(c) if !c.is_control() && self.search.len() < 40 => self.search.push(c),
            Key::Ctrl('r') => self.refresh(),
            Key::Up | Key::PageUp => self.scroll -= self.step(),
            Key::Down | Key::PageDown => self.scroll += self.step(),
            _ => return,
        }
        self.clamp_scroll();
    }

    pub fn wheel(&mut self, lines: i32) {
        self.menu = None;
        self.scroll += lines * 24;
        self.clamp_scroll();
    }

    // ---------- วาด ----------

    pub fn draw(&self, c: &mut Canvas, x: i32, y: i32) {
        let at = |r: Rect| Rect::new(r.x + x, r.y + y, r.w, r.h);
        c.fill_rect(Rect::new(x, y, self.width, self.height), PAGE.now());
        let shown = self.shown();
        let buttons = self.buttons();

        // การ์ด: วาดเฉพาะในช่องกลาง (เลื่อนแล้วไม่ล้นไปทับแถบบน/ล่าง)
        let saved = c.clip();
        c.set_clip(saved.intersect(at(self.view())));
        for (i, app) in shown.iter().enumerate() {
            let card = at(self.card(i));
            if !card.intersect(c.clip()).is_empty() {
                self.draw_card(c, card, app);
            }
        }
        for &(b, r) in &buttons {
            let r = at(r);
            match b {
                Button::Main(i) => {
                    let app = shown[i];
                    let has = self.installed_version(&app.id).is_some();
                    let busy = self.jobs.iter().any(|(id, _)| *id == app.id);
                    let label = if busy && !has { String::from("Installing...") } else if has { String::from(if app.tools { "Show commands" } else { "Open" }) } else if app.size == 0 { String::from("Install") } else { format!("Install - {}", size(app.size as u64)) };
                    button(c, r, &label, !has, busy && !has);
                }
                Button::Update(i) => {
                    let busy = self.jobs.iter().any(|(id, _)| *id == shown[i].id);
                    let label = if busy { String::from("Updating...") } else { format!("Update {}", shown[i].version) };
                    button(c, r, &label, true, busy);
                }
                Button::More(_) => {
                    c.stroke_rect(r, EDGE.now());
                    for k in 0..3 {
                        c.fill_rect(Rect::new(r.x + r.w / 2 - 6 + k * 5, r.y + r.h / 2 - 1, 2, 2), DIM.now());
                    }
                }
                Button::Remove(_) => {
                    c.fill_rect(r, PANEL.now());
                    c.stroke_rect(r, EDGE.now());
                    c.draw_text(r.x + 14, r.y + 8, "Uninstall", BAD.now());
                }
                _ => {}
            }
        }
        if shown.is_empty() {
            let text = match (&self.loading, self.tab) {
                (Some(_), _) => "Checking the store...",
                (_, Tab::Updates) => "Every app is up to date",
                (_, Tab::Installed) => "No apps installed yet",
                _ if !self.search.is_empty() => "No app has that name",
                _ => "The store is not available",
            };
            c.draw_text(x + (self.width - text_width(text)) / 2, y + self.view().y + 90, text, DIM.now());
        }
        let rows = (shown.len() as i32 + self.columns() - 1) / self.columns() * self.step();
        let view = at(self.view());
        if rows > view.h {
            let h = (view.h * view.h / rows).max(24);
            c.fill_rect(Rect::new(view.right() - 6, view.y + (view.h - h) * self.scroll / (rows - view.h), 3, h), EDGE.now());
        }
        c.set_clip(saved);

        // แถบบน: ชื่อ + ช่องค้นหา
        let a = c.draw_text_scaled(x + MARGIN, y + 10, "A", ACCENT, 2);
        c.draw_text_scaled(x + MARGIN + a, y + 10, "PP STORE", TEXT.now(), 2);
        c.fill_rect(Rect::new(x, y + TOP_H - 1, self.width, 1), EDGE.now());
        let s = at(self.search_rect());
        c.fill_rect(s, PANEL.now());
        c.stroke_rect(s, EDGE.now());
        c.stroke_rect(Rect::new(s.x + 10, s.y + 8, 9, 9), DIM.now()); // แว่นขยายแบบพิกเซล
        c.fill_rect(Rect::new(s.x + 18, s.y + 17, 3, 3), DIM.now());
        if self.search.is_empty() {
            c.draw_text(s.x + 30, s.y + 6, "Type to search apps", DIM.now());
        } else {
            let n = c.draw_text(s.x + 30, s.y + 6, &crate::desktop::fit_text(&self.search, s.w - 44), TEXT.now());
            c.fill_rect(Rect::new(s.x + 31 + n, s.y + 6, 1, 16), TEXT.now());
        }

        // แถบเครื่องมือ
        for &(b, r) in &buttons {
            let r = at(r);
            match b {
                Button::Tab(tab) => {
                    let on = tab == self.tab;
                    c.fill_rect(r, if on { PANEL.now() } else { CARD.now() });
                    c.stroke_rect(r, EDGE.now());
                    if on {
                        c.fill_rect(Rect::new(r.x, r.bottom() - 2, r.w, 2), ACCENT);
                    }
                    let name = TABS.iter().find(|t| t.0 == tab).map_or("", |t| t.1);
                    c.draw_text(r.x + 14, r.y + 7, name, if on { TEXT.now() } else { DIM.now() });
                }
                Button::UpdateAll => button(c, r, "Update all", true, false),
                Button::Refresh => {
                    c.fill_rect(r, PANEL.now());
                    c.stroke_rect(r, EDGE.now());
                    // ลูกศรวน: กรอบเว้นมุม + หัวลูกศร
                    let (cx, cy) = (r.x + 10, r.y + 9);
                    let color = if self.loading.is_some() { ACCENT } else { DIM.now() };
                    c.stroke_rect(Rect::new(cx, cy, 12, 12), color);
                    c.fill_rect(Rect::new(cx + 8, cy - 1, 5, 5), PANEL.now());
                    c.fill_rect(Rect::new(cx + 7, cy - 2, 2, 5), color);
                }
                Button::Layout => {
                    c.fill_rect(r, PANEL.now());
                    c.stroke_rect(r, EDGE.now());
                    for k in 0..4 {
                        if self.list {
                            c.stroke_rect(Rect::new(r.x + 9 + k % 2 * 8, r.y + 8 + k / 2 * 8, 6, 6), DIM.now());
                        } else if k < 3 {
                            c.fill_rect(Rect::new(r.x + 9, r.y + 9 + k * 5, 14, 2), DIM.now());
                        }
                    }
                }
                _ => {}
            }
        }

        // แถบล่าง
        let foot = y + self.height - FOOT_H;
        c.fill_rect(Rect::new(x, foot, self.width, 1), EDGE.now());
        let (text, color) = match &self.status {
            Ok(t) => (t, DIM.now()),
            Err(t) => (t, BAD.now()),
        };
        c.draw_text(x + MARGIN, foot + 5, &crate::desktop::fit_text(text, self.width - 2 * MARGIN), color);
    }

    fn draw_card(&self, c: &mut Canvas, r: Rect, app: &AppInfo) {
        c.fill_rect(r, CARD.now());
        c.stroke_rect(r, EDGE.now());
        let icon = if self.list { 48 } else { 64 };
        let (ix, iy) = (r.x + 14, r.y + if self.list { 10 } else { 16 });
        let own = app.id.strip_prefix(DEBIAN).and_then(crate::linux_apps::find); // ติดตั้งแล้ว = มีไอคอนจริง
        if own.is_none() {
            round_rect(c, Rect::new(ix, iy, icon, icon), app.color);
        }
        let (_, letter) = match own {
            Some(i) => crate::art::program_look(i),
            None => apps::icon(apps::register(app)),
        };
        if app.id.starts_with(DEBIAN) && own.is_none() {
            let first: String = app.name.chars().take(1).collect();
            c.draw_text_scaled(ix + (icon - crate::gfx::text_width_big(&first)) / 2, iy + (icon - 32) / 2, &first, Rgb(255, 255, 255), 2);
        } else if !crate::art::draw(c, ix, iy, icon, letter) {
            apps::draw_art(c, ix, iy, icon, letter);
        }

        let tx = ix + icon + 14;
        let room = r.right() - tx - 48;
        let name = crate::desktop::fit_text(&app.name, room);
        // ตัวหนา = วาดซ้ำเลื่อนหนึ่งจุด
        c.draw_text(tx, iy, &name, TEXT.now());
        c.draw_text(tx + 1, iy, &name, TEXT.now());
        let version = self.installed_version(&app.id).unwrap_or(&app.version);
        let bright = Rgb(app.color.0.saturating_add(70), app.color.1.saturating_add(70), app.color.2.saturating_add(70));
        if self.list {
            c.draw_text(tx, iy + 18, &app.about, DIM.now());
            let n = c.draw_text(tx, iy + 34, &format!("By {}   ", app.by), DIM.now());
            c.draw_text(tx + n, iy + 34, version, bright);
        } else {
            c.draw_text(tx, iy + 22, &crate::desktop::fit_text(&app.about, r.right() - tx - 10), DIM.now());
            let n = c.draw_text(tx, iy + 46, "By ", DIM.now());
            let room = r.right() - 14 - text_width(version) - 8 - (tx + n);
            c.draw_text(tx + n, iy + 46, &crate::desktop::fit_text(&app.by, room), TEXT.now());
            c.draw_text(r.right() - 14 - text_width(version), iy + 46, version, bright);
        }
    }
}

fn button(c: &mut Canvas, r: Rect, label: &str, filled: bool, busy: bool) {
    c.fill_rect(r, if busy { EDGE.now() } else if filled { PANEL.now() } else { PAGE.now() });
    c.stroke_rect(r, if busy { ACCENT } else { EDGE.now() });
    let label = crate::desktop::fit_text(label, r.w - 8);
    c.draw_text(r.x + (r.w - text_width(&label)) / 2, r.y + (r.h - 16) / 2, &label, if busy { DIM.now() } else { TEXT.now() });
}

// สี่เหลี่ยมมุมมนแบบพิกเซล: มุมบนล่างหดเข้าเป็นขั้น ๆ
fn round_rect(c: &mut Canvas, r: Rect, color: Rgb) {
    const CUT: [i32; 6] = [8, 5, 4, 2, 1, 1];
    for (i, &cut) in CUT.iter().enumerate() {
        let i = i as i32;
        c.fill_rect(Rect::new(r.x + cut, r.y + i, r.w - 2 * cut, 1), color);
        c.fill_rect(Rect::new(r.x + cut, r.bottom() - 1 - i, r.w - 2 * cut, 1), color);
    }
    c.fill_rect(Rect::new(r.x, r.y + 6, r.w, r.h - 12), color);
}
