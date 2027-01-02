use super::frames::{fit_width, FrameHub, FrameSource, Grab};
use super::macos::{self, MacAx};
use super::probes::{Actuator, AxProbe, OcrProbe};
use super::{protocol, runner, Clock, Rect};
use crate::desktop::{self, Window};
use crate::dsl::{Button, Command, Coord, To};
use crate::exec::{ExecError, PictureMap};
use crate::{keys, tr, trf};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PICTURE_W: u32 = 1024;
const NEAR_PT: f64 = 2.0;

pub fn shown(id: u32) -> Result<Window, String> {
    let w = desktop::window(id).ok_or_else(|| tr!("The window is closed.").to_string())?;
    if !w.shown {
        return Err(trf!("The window of {} is minimised, hidden or on another desktop.", w.app));
    }
    Ok(w)
}

fn near(a: &Rect, b: &Rect) -> bool {
    [(a.x0, b.x0), (a.y0, b.y0), (a.x1, b.x1), (a.y1, b.y1)].iter().all(|(p, q)| (p - q).abs() <= NEAR_PT)
}

pub fn same_window(w: &Window, known: &[(String, Option<Rect>)]) -> Option<usize> {
    let placed: Vec<usize> = (0..known.len()).filter(|i| known[*i].1.is_some_and(|f| near(&f, &w.frame))).collect();
    if let [only] = placed[..] {
        return Some(only);
    }
    let mut named = placed.into_iter().filter(|i| !w.title.is_empty() && known[*i].0 == w.title);
    named.next().filter(|_| named.next().is_none())
}

type Pointer = Arc<Mutex<(f64, f64)>>;

pub struct WindowSource {
    pub id: u32,
    pub max_w: u32,
    pub pointer: Pointer,
}

impl FrameSource for WindowSource {
    fn grab(&mut self) -> Result<Grab, String> {
        let f = shown(self.id)?.frame;
        let rgb = fit_width(desktop::capture_window(self.id, &f, self.max_w)?, self.max_w);
        let map = PictureMap { pic_w: rgb.width() as f64, pic_h: rgb.height() as f64, origin: (f.x0, f.y0), size_pts: (f.width(), f.height()) };
        Ok(Grab { rgb, map, cursor_pt: *self.pointer.lock().unwrap() })
    }
    fn part(&mut self, area: &Rect) -> Result<image::RgbImage, String> {
        shown(self.id)?;
        desktop::capture_window(self.id, area, u32::MAX)
    }
}

pub struct WindowOcr(pub u32);

impl OcrProbe for WindowOcr {
    fn read(&mut self, region: Rect) -> Result<Vec<String>, String> {
        shown(self.0)?;
        macos::image_text(&desktop::window_image(self.0, &region)?)
    }
    fn places(&mut self, picture: image::RgbImage) -> Result<Vec<super::print::Line>, String> {
        macos::picture_places(picture)
    }
}

pub fn scrolled(now: f64, by: f64, room: f64) -> f64 {
    (now + by / room).clamp(0.0, 1.0)
}

#[derive(Debug, PartialEq)]
enum Combo {
    SelectAll,
    Menu(String),
    Keys { flags: u64, code: u16 },
}

fn combo(names: &[String]) -> Result<Combo, String> {
    let codes: Vec<u16> = names.iter().map(|n| keys::keycode(n).ok_or_else(|| format!("Unknown key {}", n))).collect::<Result<_, _>>()?;
    let (mods, main): (Vec<u16>, Vec<u16>) = codes.iter().partition(|c| keys::is_modifier(**c));
    let [code] = main[..] else { return Err("One key at a time in a window in the background.".into()) };
    let flags = mods.iter().map(|m| desktop::flag_bits(*m)).fold(0, |a, b| a | b);
    let command = desktop::flag_bits(keys::CMD);
    if flags & command == 0 {
        return Ok(Combo::Keys { flags, code });
    }
    let is = |name: &str| flags == command && keys::keycode(name) == Some(code);
    // cmd with an arrow moves the caret in the text view, which takes it without the menu
    if ["up", "down", "left", "right"].iter().any(|k| keys::keycode(k) == Some(code)) {
        return Ok(Combo::Keys { flags, code });
    }
    if is("a") {
        return Ok(Combo::SelectAll);
    }
    if ["c", "x", "v"].iter().any(|k| is(k)) {
        return Err(macos::CLIPBOARD.into());
    }
    Ok(Combo::Menu(names.join("+")))
}

pub struct WindowHands {
    id: u32,
    ax: MacAx,
    pointer: Pointer,
    stop: Arc<AtomicBool>,
    since: Instant,
    dry_run: bool,
}

const LETTER_PAUSE: Duration = Duration::from_millis(3);
const CLICK_PAUSE: Duration = Duration::from_millis(15);

fn failed(e: impl Into<String>) -> ExecError {
    ExecError::Failed(e.into())
}

impl WindowHands {
    /// Before anything is pressed or typed: the person must not be in this program.
    fn check(&self) -> Result<Window, ExecError> {
        let w = self.still_there()?;
        if macos::is_active(w.pid) {
            return Err(ExecError::InFront);
        }
        Ok(w)
    }

    /// Enough for a pause or for aiming: nothing reaches the program, so the person may be in it.
    fn still_there(&self) -> Result<Window, ExecError> {
        if self.stop.load(Ordering::Relaxed) {
            return Err(ExecError::Stopped);
        }
        if desktop::watch::active() && desktop::watch::escape_since(self.since) {
            self.stop.store(true, Ordering::Relaxed);
            return Err(ExecError::Stopped);
        }
        let w = shown(self.id).map_err(failed)?;
        let bundle = macos::bundle_of(w.pid).ok_or_else(|| failed("Refused: cannot tell which app the window belongs to."))?;
        if let Some(name) = crate::forbidden::name(&bundle) {
            return Err(failed(format!("{} is not worked in.", name)));
        }
        Ok(w)
    }

    fn begin(&mut self) -> Result<Window, ExecError> {
        self.since = Instant::now();
        self.check()
    }

    fn aim(&self, map: &PictureMap, x: f64, y: f64) -> Result<(f64, f64), ExecError> {
        if x < 0.0 || y < 0.0 || x > map.pic_w || y > map.pic_h {
            return Err(failed("Absolute mouse coordinates must be within the picture."));
        }
        let pt = map.to_points(x, y);
        *self.pointer.lock().unwrap() = pt;
        Ok(pt)
    }

    fn click(&self, w: &Window, button: Button, count: u32, pt: (f64, f64)) -> Result<(), ExecError> {
        self.ax.spares_clipboard(pt).map_err(failed)?;
        if button == Button::Left && count == 1 && self.ax.click_here(pt).map_err(failed)? {
            return Ok(());
        }
        for n in 1..=count {
            for down in [true, false] {
                desktop::aside::button(w.pid, w.id, button, down, pt, n as i64).map_err(failed)?;
                std::thread::sleep(CLICK_PAUSE);
            }
        }
        Ok(())
    }

    fn tap(&self, pid: i32, code: u16, flags: u64) -> Result<(), ExecError> {
        let down = desktop::aside::key(pid, code, true, flags);
        std::thread::sleep(LETTER_PAUSE);
        down.and(desktop::aside::key(pid, code, false, flags)).map_err(failed)
    }

    fn type_text(&self, text: &str) -> Result<(), ExecError> {
        self.ax.takes_keys().map_err(failed)?;
        let mut buf = [0u8; 4];
        for ch in text.chars() {
            let pid = self.check()?.pid;
            if ch == '\n' {
                self.tap(pid, keys::RETURN, 0)?;
                continue;
            }
            let s = ch.encode_utf8(&mut buf);
            let down = desktop::aside::type_char(pid, s, true);
            std::thread::sleep(LETTER_PAUSE);
            down.and(desktop::aside::type_char(pid, s, false)).map_err(failed)?;
            std::thread::sleep(LETTER_PAUSE);
        }
        Ok(())
    }

    fn press_keys(&self, pid: i32, names: &[String]) -> Result<(), ExecError> {
        match combo(names).map_err(failed)? {
            Combo::SelectAll => self.ax.select_all().map_err(failed),
            Combo::Keys { flags, code } => {
                self.ax.takes_keys().map_err(failed)?;
                self.tap(pid, code, flags)
            }
            Combo::Menu(keys) => {
                let path = macos::menu_keys_of(pid, &keys).ok_or_else(|| failed(format!("{} does not reach a window in the background.", keys)))?;
                macos::menu_of(pid, &path, false).map(|_| ()).map_err(failed)
            }
        }
    }
}

impl Actuator for WindowHands {
    fn run(&mut self, cmd: &Command, map: &PictureMap) -> Result<(), ExecError> {
        let w = if matches!(cmd, Command::Sleep(_) | Command::Move { .. } | Command::Release) {
            self.since = Instant::now();
            self.still_there()?
        } else {
            self.begin()?
        };
        let now = *self.pointer.lock().unwrap();
        match cmd {
            Command::Move { x, y, .. } => {
                let (cx, cy) = map.to_picture(now.0, now.1);
                let to = |c: &Coord, from: f64| match c {
                    Coord::Abs(v) => *v,
                    Coord::Rel(d) => from + d,
                };
                self.aim(map, to(x, cx), to(y, cy)).map(|_| ())
            }
            Command::Click { button, count, at } => {
                let pt = match at {
                    Some((x, y)) => self.aim(map, *x, *y)?,
                    None => now,
                };
                if self.dry_run {
                    return Ok(());
                }
                self.click(&w, *button, *count, pt)
            }
            Command::Sleep(ms) => {
                let until = Instant::now() + Duration::from_millis(*ms);
                while Instant::now() < until {
                    self.still_there()?;
                    std::thread::sleep(Duration::from_millis(20).min(until.saturating_duration_since(Instant::now())));
                }
                Ok(())
            }
            Command::Release => Ok(()),
            Command::Down(_) | Command::Up { .. } => Err(failed("Dragging needs the pointer, which stays with the person while the window is in the background.")),
            Command::Hold(_) => Err(failed("Keys are not held in a window in the background; name the whole combination in one key step.")),
            _ if self.dry_run => Ok(()),
            Command::Text(t) => self.type_text(t),
            Command::Key(names) => self.press_keys(w.pid, names),
            Command::Scroll { dy, dx } => self.ax.scroll_here(now, *dy, *dx).map_err(failed),
            _ => Err(failed("This does not work in a window in the background.")),
        }
    }
    fn release_all(&mut self) -> Result<(), ExecError> {
        Ok(())
    }
    fn held(&self) -> Vec<String> {
        Vec::new()
    }
    fn cursor_pt(&self) -> (f64, f64) {
        *self.pointer.lock().unwrap()
    }
    fn press(&mut self, pt: (f64, f64), role: &str) -> Result<(), ExecError> {
        self.begin()?;
        *self.pointer.lock().unwrap() = pt;
        if self.dry_run {
            return Ok(());
        }
        self.ax.spares_clipboard(pt).map_err(failed)?;
        self.ax.press_here(pt, role).map_err(failed)
    }
    fn set(&mut self, pt: (f64, f64), to: To) -> Result<Option<String>, ExecError> {
        self.begin()?;
        if self.dry_run {
            return Ok(Some(String::new()));
        }
        self.ax.set_here(pt, to).map_err(failed)
    }
    fn menu(&mut self, path: &[String]) -> Result<String, ExecError> {
        let w = self.begin()?;
        if self.dry_run {
            return Ok(format!("pressed «{}»", path.join(" > ")));
        }
        self.ax.takes_keys().map_err(failed)?;
        macos::menu_of(w.pid, path, false).map_err(failed)
    }
}

pub fn window_engine(id: u32, out_dir: Option<PathBuf>, dry_run: bool, sink: Box<dyn FnMut(&protocol::Outbound) + Send>) -> Result<(runner::Engine, Arc<FrameHub>), String> {
    window_engine_with_stop(id, out_dir, dry_run, sink, Arc::new(AtomicBool::new(false)))
}

/// The same, with the stop flag shared with the caller (`engine serve`'s `stop`).
/// `figaro pilot --app NAME` works this way: its own `engine serve` for the one window.
pub fn window_engine_with_stop(id: u32, out_dir: Option<PathBuf>, dry_run: bool, sink: Box<dyn FnMut(&protocol::Outbound) + Send>, stop: Arc<AtomicBool>) -> Result<(runner::Engine, Arc<FrameHub>), String> {
    if !desktop::permissions().screen {
        return Err("Screen Recording is not granted: the engine cannot see frames.".into());
    }
    let w = shown(id)?;
    let pointer: Pointer = Arc::new(Mutex::new(w.frame.center()));
    let hub = FrameHub::new(Box::new(WindowSource { id, max_w: PICTURE_W, pointer: pointer.clone() }), Clock::new());
    hub.grab_now()?;
    hub.spawn(Duration::from_millis(66));
    desktop::watch::work_in(w.pid);
    desktop::watch::start();
    let hands = WindowHands { id, ax: MacAx::of_window(id), pointer, stop: stop.clone(), since: Instant::now(), dry_run };
    let cfg = runner::EngineConfig { out_dir, stop, ..Default::default() };
    Ok((runner::Engine::new(cfg, hub.clone(), Box::new(hands), Box::new(MacAx::of_window(id)), Box::new(WindowOcr(id)), sink), hub))
}

/// The front shown window of the app named `app` (as `--windows` names it, any case).
pub fn window_of(app: &str) -> Option<Window> {
    let want = app.trim().to_lowercase();
    desktop::windows().into_iter().find(|w| w.shown && w.app.to_lowercase() == want)
}

pub fn print_windows() -> i32 {
    for w in desktop::windows() {
        println!("{}", serde_json::json!(w));
    }
    0
}

pub fn look(args: &[String]) -> i32 {
    let Some(id) = args.first().and_then(|a| a.parse::<u32>().ok()) else {
        eprintln!("usage: --window-look ID [OUT.png] (ID from --windows)");
        return 2;
    };
    match look_at(id, args.get(1)) {
        Ok(line) => {
            println!("{}", line);
            0
        }
        Err(e) => {
            eprintln!("{}", e);
            1
        }
    }
}

fn look_at(id: u32, out: Option<&String>) -> Result<serde_json::Value, String> {
    let w = shown(id)?;
    let mut ax = MacAx::of_window(id);
    let state = ax.snapshot()?;
    if let Some(name) = crate::forbidden::name(&state.bundle) {
        return Err(trf!("Figaro does not work in {}.", name));
    }
    let controls = ax.elements(200)?;
    let grab = WindowSource { id, max_w: PICTURE_W, pointer: Pointer::default() }.grab()?;
    let text = WindowOcr(id).read(w.frame)?;
    if let Some(path) = out {
        grab.rgb.save(path).map_err(|e| e.to_string())?;
    }
    Ok(serde_json::json!({"window": w, "state": state, "controls": controls.items, "more": controls.more, "picture": [grab.rgb.width(), grab.rgb.height()], "text": text}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(title: &str) -> Window {
        Window { id: 7, pid: 1, app: "Notes".into(), title: title.into(), frame: Rect::new(100.0, 50.0, 500.0, 450.0), shown: true }
    }

    fn keys_of(line: &str) -> Vec<String> {
        line.split('+').map(String::from).collect()
    }

    #[test]
    fn a_plain_key_goes_to_the_window() {
        assert_eq!(combo(&keys_of("return")), Ok(Combo::Keys { flags: 0, code: keys::RETURN }));
        assert_eq!(combo(&keys_of("shift+return")), Ok(Combo::Keys { flags: desktop::flag_bits(keys::SHIFT), code: keys::RETURN }));
    }

    #[test]
    fn a_shortcut_is_found_another_way() {
        assert_eq!(combo(&keys_of("cmd+a")), Ok(Combo::SelectAll));
        assert_eq!(combo(&keys_of("cmd+s")), Ok(Combo::Menu("cmd+s".into())));
        assert_eq!(combo(&keys_of("cmd+shift+a")), Ok(Combo::Menu("cmd+shift+a".into())));
        let down = keys::keycode("down").unwrap();
        assert_eq!(combo(&keys_of("cmd+down")), Ok(Combo::Keys { flags: desktop::flag_bits(keys::CMD), code: down }));
    }

    #[test]
    fn the_clipboard_stays_with_the_person() {
        for k in ["cmd+c", "cmd+x", "cmd+v"] {
            assert!(combo(&keys_of(k)).unwrap_err().contains("clipboard"), "{}", k);
        }
        assert!(combo(&keys_of("cmd")).is_err());
    }

    #[test]
    fn a_scroll_stays_within_the_contents() {
        assert_eq!(scrolled(0.0, 300.0, 1200.0), 0.25);
        assert_eq!(scrolled(0.9, 300.0, 1200.0), 1.0);
        assert_eq!(scrolled(0.1, -300.0, 1200.0), 0.0);
    }

    #[test]
    fn a_window_is_known_by_its_place() {
        let known = vec![("Other".to_string(), Some(Rect::new(0.0, 0.0, 400.0, 400.0))), ("Renamed".to_string(), Some(Rect::new(101.0, 50.0, 500.0, 449.0)))];
        assert_eq!(same_window(&window("Plan"), &known), Some(1));
    }

    #[test]
    fn two_windows_in_one_place_are_told_by_title() {
        let f = Some(window("").frame);
        let known = vec![("Draft".to_string(), f), ("Plan".to_string(), f)];
        assert_eq!(same_window(&window("Plan"), &known), Some(1));
    }

    #[test]
    fn a_window_that_cannot_be_told_is_not_guessed() {
        let f = Some(window("").frame);
        assert_eq!(same_window(&window("Plan"), &[("Plan".to_string(), f), ("Plan".to_string(), f)]), None);
        assert_eq!(same_window(&window(""), &[(String::new(), f), (String::new(), f)]), None);
        assert_eq!(same_window(&window("Plan"), &[("Plan".to_string(), Some(Rect::new(0.0, 0.0, 400.0, 400.0)))]), None);
        assert_eq!(same_window(&window("Plan"), &[("Plan".to_string(), None)]), None);
    }
}
