//! Real probes on macOS: Accessibility (AXUIElement C API) and OCR (Vision).

use super::probes::{item_called, may_fill, range_words, same_text, set_value_words, short_title, state_words, Listing, AxElement, AxHit, AxProbe, AxQuery, AxSnapshot, Found, OcrProbe, CONTROL_ROLES, TEXT_FIELDS};
use super::Rect;
use crate::dsl::To;
use core_foundation::array::{CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation::base::{CFGetTypeID, CFRelease, CFRetain, CFTypeRef, TCFType};
use core_foundation::string::{CFString, CFStringGetTypeID, CFStringRef};
use std::collections::VecDeque;
use std::ffi::c_void;

type AXUIElementRef = *const c_void;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementCreateSystemWide() -> AXUIElementRef;
    fn AXUIElementCopyAttributeValue(el: AXUIElementRef, attr: CFStringRef, out: *mut CFTypeRef) -> i32;
    fn AXUIElementSetMessagingTimeout(el: AXUIElementRef, seconds: f32) -> i32;
    fn AXUIElementSetAttributeValue(el: AXUIElementRef, attr: CFStringRef, value: CFTypeRef) -> i32;
    fn AXUIElementIsAttributeSettable(el: AXUIElementRef, attr: CFStringRef, out: *mut u8) -> i32;
    fn AXUIElementCreateApplication(pid: i32) -> AXUIElementRef;
    fn AXValueGetValue(v: CFTypeRef, ty: u32, out: *mut c_void) -> bool;
    fn AXValueCreate(ty: u32, value: *const c_void) -> CFTypeRef;
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCopyElementAtPosition(el: AXUIElementRef, x: f32, y: f32, out: *mut AXUIElementRef) -> i32;
    fn AXUIElementCopyParameterizedAttributeValue(el: AXUIElementRef, attr: CFStringRef, of: CFTypeRef, out: *mut CFTypeRef) -> i32;
    fn AXUIElementCopyActionNames(el: AXUIElementRef, out: *mut CFArrayRef) -> i32;
    fn AXUIElementPerformAction(el: AXUIElementRef, action: CFStringRef) -> i32;
    fn AXUIElementGetPid(el: AXUIElementRef, pid: *mut i32) -> i32;
    fn AXUIElementCopyMultipleAttributeValues(el: AXUIElementRef, attrs: CFArrayRef, options: u32, out: *mut CFArrayRef) -> i32;
    fn AXValueGetTypeID() -> core_foundation::base::CFTypeID;
    fn AXValueGetType(v: CFTypeRef) -> u32;
    fn GetFrontProcess(psn: *mut [u32; 2]) -> i16;
    fn GetProcessPID(psn: *const [u32; 2], pid: *mut i32) -> i32;
}

/// AX calls into a busy app give up after this long instead of the system's 6 s.
const AX_TIMEOUT_S: f32 = 0.25;

const AX_POINT: u32 = 1;
const AX_SIZE: u32 = 2;
const AX_RANGE: u32 = 4;
/// `kAXValueAXErrorType`: put in place of an attribute that could not be read.
const AX_ERROR: u32 = 5;

/// An owned CF reference, released on drop.
struct Owned(CFTypeRef);
impl Drop for Owned {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CFRelease(self.0) };
        }
    }
}

/// `kAXErrorFailure`: something went wrong, no telling what.
const AX_FAILURE: i32 = -25200;
/// `kAXErrorCannotComplete`: the app did not answer in time.
const AX_NO_ANSWER: i32 = -25204;
/// `kAXErrorInvalidUIElement`: the element is gone.
const AX_GONE: i32 = -25202;
/// Optional attributes can be unsupported or have no value without an IPC failure.
const AX_UNSUPPORTED: i32 = -25205;
const AX_NO_VALUE: i32 = -25212;

fn try_attr(el: AXUIElementRef, name: &str) -> Result<Option<Owned>, i32> {
    let key = CFString::new(name);
    let mut out: CFTypeRef = std::ptr::null();
    match unsafe { AXUIElementCopyAttributeValue(el, key.as_concrete_TypeRef(), &mut out) } {
        0 => Ok((!out.is_null()).then(|| Owned(out))),
        e => Err(e),
    }
}

fn copy_attr(el: AXUIElementRef, name: &str) -> Option<Owned> {
    try_attr(el, name).ok().flatten()
}

/// A URL attribute (AXURL, AXDocument as a URL) as text.
fn attr_url(el: AXUIElementRef, name: &str) -> Option<String> {
    let v = copy_attr(el, name)?;
    unsafe {
        if CFGetTypeID(v.0) != core_foundation::url::CFURLGetTypeID() {
            return None;
        }
        let url = v.0 as core_foundation::url::CFURLRef;
        // Finder gives file reference URLs (file:///.file/id=…): ask for the path form
        let path = CFURLCreateFilePathURL(std::ptr::null(), url, std::ptr::null_mut());
        if !path.is_null() {
            return Some(core_foundation::url::CFURL::wrap_under_create_rule(path).get_string().to_string());
        }
        Some(core_foundation::url::CFURL::wrap_under_get_rule(url).get_string().to_string())
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFURLCreateFilePathURL(alloc: CFTypeRef, url: core_foundation::url::CFURLRef, error: *mut CFTypeRef) -> core_foundation::url::CFURLRef;
}

/// The folder a Finder view shows: the parent of the first item in it. An empty
/// folder tells nothing.
fn folder_of_view(view: AXUIElementRef) -> Option<String> {
    let mut queue: VecDeque<(Owned, usize)> = VecDeque::from([(Owned(unsafe { CFRetain(view) }), 0)]);
    let mut seen = 0;
    while let Some((el, depth)) = queue.pop_front() {
        seen += 1;
        if seen > 400 {
            return None;
        }
        if let Some(u) = attr_url(el.0, "AXURL").filter(|u| u.starts_with("file://")) {
            let p = file_path(&u);
            return std::path::Path::new(&p).parent().map(|d| d.to_string_lossy().to_string());
        }
        if depth < 6 {
            for c in children(el.0) {
                queue.push_back((c, depth + 1));
            }
        }
    }
    None
}

fn attr_string(el: AXUIElementRef, name: &str) -> Option<String> {
    el.string(name)
}

fn attr_int(el: AXUIElementRef, name: &str) -> Option<i64> {
    el.int(name)
}

fn attr_f64(el: AXUIElementRef, name: &str) -> Option<f64> {
    el.number(name)
}

fn attr_frame(el: AXUIElementRef) -> Option<Rect> {
    el.frame()
}

fn attr_bool(el: AXUIElementRef, name: &str) -> Option<bool> {
    el.boolean(name)
}

/// An element's attributes: asked one by one, or taken from what `Attrs` read at once.
trait Reads {
    fn raw(&self, name: &str) -> Option<Owned>;

    fn string(&self, name: &str) -> Option<String> {
        let v = self.raw(name)?;
        unsafe { (CFGetTypeID(v.0) == CFStringGetTypeID()).then(|| CFString::wrap_under_get_rule(v.0 as CFStringRef).to_string()) }
    }

    fn boolean(&self, name: &str) -> Option<bool> {
        use core_foundation::boolean::{kCFBooleanTrue, CFBooleanGetTypeID};
        let v = self.raw(name)?;
        unsafe { (CFGetTypeID(v.0) == CFBooleanGetTypeID()).then(|| v.0 == kCFBooleanTrue as CFTypeRef) }
    }

    /// A number or a boolean: the value of a check box, a switch, a radio button.
    fn int(&self, name: &str) -> Option<i64> {
        use core_foundation::number::{CFNumber, CFNumberGetTypeID, CFNumberRef};
        let v = self.raw(name)?;
        unsafe {
            if CFGetTypeID(v.0) == CFNumberGetTypeID() {
                return CFNumber::wrap_under_get_rule(v.0 as CFNumberRef).to_i64();
            }
        }
        self.boolean(name).map(i64::from)
    }

    fn number(&self, name: &str) -> Option<f64> {
        use core_foundation::number::{CFNumber, CFNumberGetTypeID, CFNumberRef};
        let v = self.raw(name)?;
        unsafe { (CFGetTypeID(v.0) == CFNumberGetTypeID()).then(|| CFNumber::wrap_under_get_rule(v.0 as CFNumberRef).to_f64()).flatten() }
    }

    fn frame(&self) -> Option<Rect> {
        let pos = self.raw("AXPosition")?;
        let size = self.raw("AXSize")?;
        let mut p = [0f64; 2];
        let mut s = [0f64; 2];
        unsafe {
            if !AXValueGetValue(pos.0, AX_POINT, p.as_mut_ptr() as *mut c_void) || !AXValueGetValue(size.0, AX_SIZE, s.as_mut_ptr() as *mut c_void) {
                return None;
            }
        }
        Some(Rect::new(p[0], p[1], p[0] + s[0], p[1] + s[1]))
    }

    fn kids(&self) -> Vec<Owned> {
        self.raw("AXChildren").map(items).unwrap_or_default()
    }
}

impl Reads for AXUIElementRef {
    fn raw(&self, name: &str) -> Option<Owned> {
        copy_attr(*self, name)
    }
}

/// Several attributes of one element read in one request to its app: each request waits
/// for the app's answer, and a dense window has thousands of elements. One not read
/// together is asked for alone when wanted.
struct Attrs {
    el: AXUIElementRef,
    got: Vec<(&'static str, Option<Owned>)>,
    /// The app did not answer for some of them: a missing one proves nothing.
    lost: bool,
}

impl Attrs {
    fn read(el: AXUIElementRef, names: &[&'static str]) -> Self {
        let mut a = Attrs { el, got: Vec::with_capacity(16), lost: false };
        a.more(names);
        a
    }

    /// These too, in one more request.
    fn more(&mut self, names: &[&'static str]) {
        use core_foundation::array::CFArray;
        let names: Vec<&'static str> = names.iter().copied().filter(|n| !self.got.iter().any(|(m, _)| m == n)).collect();
        if names.is_empty() {
            return;
        }
        let keys: Vec<CFString> = names.iter().map(|n| CFString::new(n)).collect();
        let keys = CFArray::from_CFTypes(&keys);
        let mut out: CFArrayRef = std::ptr::null();
        let err = unsafe { AXUIElementCopyMultipleAttributeValues(self.el, keys.as_concrete_TypeRef(), 0, &mut out) };
        if err == 0 && !out.is_null() {
            let all = Owned(out as CFTypeRef);
            let n = unsafe { CFArrayGetCount(all.0 as CFArrayRef) };
            for (i, name) in names.into_iter().enumerate() {
                let v = if (i as isize) < n { unsafe { CFArrayGetValueAtIndex(all.0 as CFArrayRef, i as isize) } } else { std::ptr::null() };
                self.lost |= refused(v);
                self.got.push((name, usable(v).then(|| Owned(unsafe { CFRetain(v) }))));
            }
            return;
        }
        // a busy app or a gone element: asked one by one, it would only make us wait again
        let quiet = err == AX_NO_ANSWER || err == AX_GONE;
        self.lost |= quiet;
        for name in names {
            let v = if quiet { Ok(None) } else { try_attr(self.el, name) };
            self.lost |= v.as_ref().is_err_and(|e| !not_there(*e));
            self.got.push((name, v.ok().flatten()));
        }
    }
}

impl Reads for Attrs {
    fn raw(&self, name: &str) -> Option<Owned> {
        match self.got.iter().find(|(n, _)| *n == name) {
            Some((_, v)) => v.as_ref().map(|v| Owned(unsafe { CFRetain(v.0) })),
            None => copy_attr(self.el, name),
        }
    }
}

/// A value read together with others, not an error or a null put in its place.
fn usable(v: CFTypeRef) -> bool {
    use core_foundation::base::kCFNull;
    unsafe { !v.is_null() && !std::ptr::eq(v, kCFNull) && !(CFGetTypeID(v) == AXValueGetTypeID() && AXValueGetType(v) == AX_ERROR) }
}

/// The element has no such attribute, or nothing in it: an answer, not a failure.
fn not_there(code: i32) -> bool {
    [AX_UNSUPPORTED, AX_NO_VALUE].contains(&code)
}

/// An error put in the place of a value read together with others.
fn refused(v: CFTypeRef) -> bool {
    let mut code = 0i32;
    unsafe { !v.is_null() && CFGetTypeID(v) == AXValueGetTypeID() && AXValueGetType(v) == AX_ERROR && AXValueGetValue(v, AX_ERROR, &mut code as *mut i32 as *mut c_void) && !not_there(code) }
}

/// A slider's value and its ends; equal ends when it does not name them.
fn range(el: &impl Reads) -> Option<(f64, f64, f64)> {
    let v = el.number("AXValue")?;
    Some(el.number("AXMinValue").zip(el.number("AXMaxValue")).map_or((v, 0.0, 0.0), |(min, max)| (v, min, max)))
}

fn state(el: &impl Reads, role: &str) -> String {
    let own = match role {
        "AXSlider" | "AXIncrementor" => range(el).map(|(v, min, max)| range_words(v, min, max)),
        "AXPopUpButton" => el.string("AXValue").filter(|v| !v.trim().is_empty()).map(|v| short_title(&v)),
        "AXDisclosureTriangle" => el.int("AXValue").map(|v| if v == 0 { "closed".into() } else { "open".into() }),
        _ => None,
    };
    if let Some(own) = own {
        let rest = state_words(el.boolean("AXEnabled"), None, None);
        return if rest.is_empty() { own } else { format!("{}, {}", own, rest) };
    }
    let toggled = matches!(role, "AXCheckBox" | "AXRadioButton").then(|| el.int("AXValue")).flatten();
    let selected = matches!(role, "AXTab" | "AXCell" | "AXRow").then(|| el.boolean("AXSelected")).flatten();
    state_words(el.boolean("AXEnabled"), toggled, selected)
}

fn children(el: AXUIElementRef) -> Vec<Owned> {
    children_or(el).unwrap_or_default()
}

/// `None` when the app did not answer, which is not «no children».
fn children_or(el: AXUIElementRef) -> Option<Vec<Owned>> {
    match try_attr(el, "AXChildren") {
        Ok(Some(arr)) => Some(items(arr)),
        Ok(None) | Err(AX_UNSUPPORTED | AX_NO_VALUE) => Some(vec![]),
        Err(_) => None,
    }
}

fn items(arr: Owned) -> Vec<Owned> {
    unsafe {
        if CFGetTypeID(arr.0) != CFArrayGetTypeID() {
            return vec![];
        }
        let a = arr.0 as CFArrayRef;
        (0..CFArrayGetCount(a))
            .map(|i| {
                let v = CFArrayGetValueAtIndex(a, i);
                CFRetain(v);
                Owned(v)
            })
            .collect()
    }
}

fn action_names(el: AXUIElementRef) -> Vec<String> {
    let mut out: CFArrayRef = std::ptr::null();
    if unsafe { AXUIElementCopyActionNames(el, &mut out) } != 0 || out.is_null() {
        return vec![];
    }
    let arr = Owned(out as CFTypeRef);
    unsafe {
        let a = arr.0 as CFArrayRef;
        (0..CFArrayGetCount(a))
            .filter_map(|i| {
                let v = CFArrayGetValueAtIndex(a, i);
                (CFGetTypeID(v) == CFStringGetTypeID()).then(|| CFString::wrap_under_get_rule(v as CFStringRef).to_string())
            })
            .collect()
    }
}

/// The topmost element under `pt` (desktop points) that belongs to another process.
fn element_at(pt: (f64, f64)) -> Option<Owned> {
    let sys = Owned(unsafe { AXUIElementCreateSystemWide() });
    unsafe { AXUIElementSetMessagingTimeout(sys.0, AX_TIMEOUT_S) };
    let mut out: AXUIElementRef = std::ptr::null();
    if unsafe { AXUIElementCopyElementAtPosition(sys.0, pt.0 as f32, pt.1 as f32, &mut out) } != 0 || out.is_null() {
        return None;
    }
    let el = Owned(out);
    unsafe { AXUIElementSetMessagingTimeout(el.0, AX_TIMEOUT_S) };
    let mut pid = 0i32;
    if unsafe { AXUIElementGetPid(el.0, &mut pid) } == 0 && pid == std::process::id() as i32 {
        // our own window is never a target: what the front app has there
        let app = copy_attr(sys.0, "AXFocusedApplication")?;
        unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
        let mut below: AXUIElementRef = std::ptr::null();
        if unsafe { AXUIElementCopyElementAtPosition(app.0, pt.0 as f32, pt.1 as f32, &mut below) } != 0 || below.is_null() {
            return None;
        }
        let below = Owned(below);
        unsafe { AXUIElementSetMessagingTimeout(below.0, AX_TIMEOUT_S) };
        return Some(below);
    }
    Some(el)
}

fn title_of(el: AXUIElementRef) -> String {
    attr_string(el, "AXTitle")
        .filter(|t| !t.is_empty())
        .or_else(|| attr_string(el, "AXDescription").filter(|t| !t.is_empty()))
        .or_else(|| attr_string(el, "AXValue"))
        .unwrap_or_default()
}

fn is_secure(el: &impl Reads) -> bool {
    el.string("AXSubrole").as_deref() == Some("AXSecureTextField")
}

/// The three buttons in a window's corner have no name of their own. As nameless numbers in
/// the list they were pressed for something on the page, and the window with the work closed.
fn window_button(subrole: &str) -> Option<&'static str> {
    match subrole {
        "AXCloseButton" => Some("Close window"),
        "AXMinimizeButton" => Some("Minimize window"),
        "AXZoomButton" | "AXFullScreenButton" => Some("Zoom window"),
        _ => None,
    }
}

/// The name the list of controls gives an element, if it has one. What was typed into a
/// field is never read: its placeholder or the label beside it names it.
fn name_of(el: &impl Reads, role: &str) -> Option<String> {
    if let Some(name) = el.string("AXSubrole").as_deref().and_then(window_button) {
        return Some(name.to_string());
    }
    let said = |t: Option<String>| t.filter(|t| !t.trim().is_empty());
    let field = TEXT_FIELDS.contains(&role) || is_secure(el);
    let label = || el.raw("AXTitleUIElement").and_then(|l| said(attr_string(l.0, "AXValue")).or_else(|| said(attr_string(l.0, "AXTitle")))).map(|t| t.trim().trim_end_matches(':').to_string());
    said(el.string("AXTitle"))
        .or_else(|| said(el.string("AXDescription")))
        .or_else(|| (field || role == "AXPopUpButton").then(label).flatten())
        .or_else(|| said(el.string("AXPlaceholderValue")))
        .or_else(|| said(el.string("AXHelp")))
        .or_else(|| if field { None } else { said(el.string("AXValue")) })
}

/// Asked of every element on the way: what it is, where, and what is inside.
/// Containers whose name tells where a control is: two «Home» in two toolbars.
const GROUP_ROLES: &[&str] = &["AXGroup", "AXToolbar", "AXTabGroup", "AXSplitGroup", "AXScrollArea", "AXList", "AXOutline", "AXTable", "AXSheet", "AXPopover", "AXRadioGroup", "AXLayoutArea", "AXDrawer"];
const SHAPE: &[&str] = &["AXRole", "AXSubrole", "AXChildren", "AXPosition", "AXSize"];
/// Asked of a control besides: what may name it, and its state.
const SAID: &[&str] = &["AXTitle", "AXDescription", "AXPlaceholderValue", "AXHelp", "AXEnabled", "AXSelected"];

/// What else a control is asked for its name and state. A field's text is never read for
/// the list, and in an editor it may be a whole document.
fn said_too(role: &str, field: bool) -> &'static [&'static str] {
    match role {
        "AXSlider" | "AXIncrementor" => &["AXValue", "AXMinValue", "AXMaxValue"],
        "AXPopUpButton" => &["AXValue", "AXTitleUIElement"],
        _ if field => &["AXTitleUIElement"],
        _ => &["AXValue"],
    }
}

fn describe(el: AXUIElementRef) -> AxHit {
    /// A label's control is this near; further up are panes and the page.
    const PARENTS: usize = 3;
    let named = |e: AXUIElementRef, role: &str| if TEXT_FIELDS.contains(&role) || role == "AXPopUpButton" { name_of(&e, role).unwrap_or_default() } else { title_of(e) };
    let own = attr_string(el, "AXRole").unwrap_or_default();
    let title = named(el, &own);
    let mut in_web = false;
    let mut around = Vec::new();
    let mut inside = String::new();
    let mut up = copy_attr(el, "AXParent");
    for n in 0..40 {
        let Some(p) = up else { break };
        let role = attr_string(p.0, "AXRole").unwrap_or_default();
        if role == "AXWebArea" { in_web = true; }
        if role == "AXWindow" { break; }
        if inside.is_empty() && GROUP_ROLES.contains(&role.as_str()) {
            inside = ["AXTitle", "AXDescription"].iter().find_map(|name| attr_string(p.0, name).filter(|t| !t.trim().is_empty())).map(|t| short_title(&t)).unwrap_or_default();
        }
        if !in_web && n < PARENTS {
            let title = named(p.0, &role);
            around.push((role, title, attr_string(p.0, "AXIdentifier").unwrap_or_default()));
        }
        up = copy_attr(p.0, "AXParent");
    }
    let mut pid = 0i32;
    let bundle = if unsafe { AXUIElementGetPid(el, &mut pid) } == 0 { bundle_of(pid) } else { None };
    AxHit {
        bundle: bundle.unwrap_or_default(),
        around,
        inside,
        role: own,
        title,
        frame: attr_frame(el),
        enabled: attr_bool(el, "AXEnabled").unwrap_or(true),
        pressable: action_names(el).iter().any(|a| a == "AXPress"),
        in_web,
        id: attr_string(el, "AXIdentifier").unwrap_or_default(),
    }
}

/// Bundle id of a running app by its process id.
pub fn bundle_of(pid: i32) -> Option<String> {
    let app = objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    app.bundleIdentifier().map(|s| s.to_string())
}

/// `AXPress` on the element under `pt`, if it still has `role`. The pointer does not move.
pub fn press_at(pt: (f64, f64), role: &str) -> Result<(), String> {
    MacAx::trusted()?;
    press_on(element_at(pt), pt, role)
}

fn press_on(el: Option<Owned>, pt: (f64, f64), role: &str) -> Result<(), String> {
    let el = el.ok_or_else(|| format!("No element under {:.0},{:.0}.", pt.0, pt.1))?;
    let now = attr_string(el.0, "AXRole").unwrap_or_default();
    if now != role {
        return Err(format!("The element under {:.0},{:.0} became {} instead of {}.", pt.0, pt.1, now, role));
    }
    let action = CFString::new("AXPress");
    match unsafe { AXUIElementPerformAction(el.0, action.as_concrete_TypeRef()) } {
        e if press_refused(e) => Err(format!("AXPress on {} failed ({}).", role, e)),
        _ => Ok(()),
    }
}

/// An item of the front app's menu bar pressed by its names, with no pointer and no
/// picture: `File > New`, or `New Slide` alone. The Apple menu is left out: shutting
/// down and logging out are not the app's own work. Says what was pressed.
pub fn menu_at(path: &[String]) -> Result<String, String> {
    MacAx::trusted()?;
    menu_of(front_pid().ok_or("No app is in front.")?, path, true)
}

pub const CLIPBOARD: &str = "The clipboard is the person's while they work: type the text instead of pasting it.";

fn takes_clipboard(item: AXUIElementRef) -> bool {
    let text = |name: &str| attr_string(item, name).unwrap_or_default();
    super::probes::takes_clipboard(&text("AXIdentifier"), &text("AXMenuItemCmdChar"), attr_int(item, "AXMenuItemCmdModifiers").unwrap_or(0))
}

pub fn menu_of(pid: i32, path: &[String], clipboard: bool) -> Result<String, String> {
    if let Some(f) = bundle_of(pid).and_then(|b| crate::forbidden::name(&b)) {
        return Err(format!("{} is not worked in.", f));
    }
    let app = Owned(unsafe { AXUIElementCreateApplication(pid) });
    unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
    let bar = copy_attr(app.0, "AXMenuBar").ok_or("The app in front has no menu bar.")?;
    let mut items = Vec::new();
    for (i, top) in children(bar.0).into_iter().enumerate() {
        let title = attr_string(top.0, "AXTitle").unwrap_or_default();
        if i == 0 && title == "Apple" {
            continue;
        }
        menu_items(top, vec![title], &mut items, 0);
    }
    let paths: Vec<Vec<String>> = items.iter().map(|(_, p)| p.clone()).collect();
    let i = super::probes::menu_item(&paths, path)?;
    let (item, names) = &items[i];
    let named = names.join(" > ");
    if !clipboard && takes_clipboard(item.0) {
        return Err(CLIPBOARD.into());
    }
    if attr_bool(item.0, "AXEnabled") == Some(false) {
        return Err(format!("«{}» is greyed out now: the app does not allow it here.", named));
    }
    if children(item.0).iter().any(|k| attr_string(k.0, "AXRole").as_deref() == Some("AXMenu")) {
        return Err(format!("«{}» is a menu of its own; name an item in it: menu {} > …", named, named));
    }
    if !act(item.0, "AXPress") {
        return Err(format!("«{}» did not take the press; click it in the menu instead.", named));
    }
    Ok(format!("pressed «{}»", named))
}

pub struct Front {
    pub page: String,
    pub address_field: Option<String>,
}

pub fn browser_page(pid: i32) -> Option<Front> {
    MacAx::trusted().ok()?;
    let app = Owned(unsafe { AXUIElementCreateApplication(pid) });
    unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
    let window = copy_attr(app.0, "AXFocusedWindow").or_else(|| copy_attr(app.0, "AXMainWindow")).or_else(|| copy_attr(app.0, "AXWindows").map(items)?.into_iter().next())?;
    let page = attr_string(window.0, "AXDocument").unwrap_or_default();
    let address_field = copy_attr(app.0, "AXFocusedUIElement")
        .filter(|f| matches!(attr_string(f.0, "AXRole").as_deref(), Some("AXTextField" | "AXComboBox")) && !describe(f.0).in_web)
        .map(|f| attr_string(f.0, "AXValue").unwrap_or_default());
    Some(Front { page, address_field })
}

fn tab_buttons(el: AXUIElementRef, depth: usize, left: &mut usize, out: &mut Vec<Owned>) {
    if depth > 12 {
        return;
    }
    for c in children(el) {
        if *left == 0 {
            return;
        }
        *left -= 1;
        match attr_string(c.0, "AXRole").as_deref() {
            Some("AXWebArea") => {}
            Some("AXRadioButton") if attr_string(c.0, "AXSubrole").as_deref() == Some("AXTabButton") => out.push(c),
            _ => tab_buttons(c.0, depth + 1, left, out),
        }
    }
}

fn tab_title(t: &Owned) -> String {
    attr_string(t.0, "AXTitle").filter(|s| !s.is_empty()).or_else(|| attr_string(t.0, "AXDescription")).unwrap_or_default()
}

/// Is the tab chosen in its window?
fn chosen(t: &Owned) -> bool {
    attr_int(t.0, "AXValue") == Some(1) || attr_bool(t.0, "AXValue") == Some(true)
}

/// Where the tab in front stands, when `page` is the one it shows (`Err`: it shows another).
/// Asked again for a moment while the tab chosen in the strip has not the window's title.
pub fn tab_of(pid: i32, page: &str) -> Result<Option<crate::tabs::Stand>, ()> {
    for wait in [0, 60, 120, 240] {
        std::thread::sleep(std::time::Duration::from_millis(wait));
        let stand = tab_stands(pid);
        if browser_page(pid).is_some_and(|f| f.page != page) {
            return Err(());
        }
        if stand.is_some() {
            return Ok(stand);
        }
    }
    Ok(None)
}

/// `None`: the tabs cannot be read, or the one chosen is not yet the one shown.
fn tab_stands(pid: i32) -> Option<crate::tabs::Stand> {
    MacAx::trusted().ok()?;
    let app = Owned(unsafe { AXUIElementCreateApplication(pid) });
    unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
    let window = copy_attr(app.0, "AXFocusedWindow").or_else(|| copy_attr(app.0, "AXMainWindow"))?;
    let mut tabs = Vec::new();
    tab_buttons(window.0, 0, &mut 1500, &mut tabs);
    let nth = tabs.iter().position(chosen)?;
    let title = attr_string(window.0, "AXTitle")?;
    let shown = crate::tabs::is_tab_of(&tab_title(&tabs[nth]), &title);
    shown.then(|| crate::tabs::Stand { window: unsafe { core_foundation::base::CFHash(window.0) }, nth, of: tabs.len() })
}

/// Brings the tab `named` whose page is `right` to the front, the one at `first` before others; when
/// there is none, the tab that was in front comes back.
pub fn show_tab(pid: i32, first: Option<usize>, named: &dyn Fn(&str) -> bool, right: &dyn Fn(&str) -> bool) -> bool {
    if MacAx::trusted().is_err() || bundle_of(pid).is_some_and(|b| crate::forbidden::name(&b).is_some()) {
        return false;
    }
    let app = Owned(unsafe { AXUIElementCreateApplication(pid) });
    unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
    let page = |w: &Owned| attr_string(w.0, "AXDocument").unwrap_or_default();
    for window in copy_attr(app.0, "AXWindows").map(items).unwrap_or_default() {
        if right(&page(&window)) {
            return act(window.0, "AXRaise");
        }
        let mut tabs = Vec::new();
        tab_buttons(window.0, 0, &mut 1500, &mut tabs);
        let before = tabs.iter().position(chosen);
        let mut like: Vec<usize> = (0..tabs.len()).filter(|i| Some(*i) != before && named(&tab_title(&tabs[*i]))).collect();
        like.sort_by_key(|i| Some(*i) != first);
        like.truncate(3);
        let mut left = false;
        for i in like {
            left |= act(tabs[i].0, "AXPress");
            let began = std::time::Instant::now();
            while began.elapsed() < std::time::Duration::from_millis(700) {
                if right(&page(&window)) {
                    act(window.0, "AXRaise");
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
        }
        if let Some(b) = before.filter(|_| left) {
            act(tabs[b].0, "AXPress");
        }
    }
    false
}

/// Every item of a menu, with the names leading to it; a menu inside one is gone into.
/// The item of the front app's menu bar that `combo` presses, by the shortcut the menu
/// shows next to it. `None`: no item shows it, or the menus cannot be read.
pub fn menu_for_keys(combo: &str) -> Option<Vec<String>> {
    menu_keys_of(front_pid()?, combo)
}

pub fn menu_keys_of(pid: i32, combo: &str) -> Option<Vec<String>> {
    let want = super::probes::shortcut(combo)?;
    MacAx::trusted().ok()?;
    let app = Owned(unsafe { AXUIElementCreateApplication(pid) });
    unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
    let bar = copy_attr(app.0, "AXMenuBar")?;
    let mut items = Vec::new();
    for top in children(bar.0) {
        let title = attr_string(top.0, "AXTitle").unwrap_or_default();
        menu_items(top, vec![title], &mut items, 0);
    }
    items.into_iter().find(|(el, _)| attr_string(el.0, "AXMenuItemCmdChar").is_some_and(|k| super::probes::shortcut_is(&want, &k, attr_int(el.0, "AXMenuItemCmdModifiers").unwrap_or(0)))).map(|(_, p)| p)
}

fn menu_items(el: Owned, path: Vec<String>, out: &mut Vec<(Owned, Vec<String>)>, depth: usize) {
    if depth > 0 {
        out.push((Owned(unsafe { CFRetain(el.0) }), path.clone()));
    }
    if depth > 3 || out.len() > 4000 {
        return;
    }
    for menu in children(el.0).into_iter().filter(|k| attr_string(k.0, "AXRole").as_deref() == Some("AXMenu")) {
        for item in children(menu.0) {
            let title = attr_string(item.0, "AXTitle").unwrap_or_default();
            if title.trim().is_empty() {
                continue;
            }
            let mut p = path.clone();
            p.push(title);
            menu_items(item, p, out, depth + 1);
        }
    }
}

/// The control under `pt` brought to a state by its own Accessibility attributes: no
/// pointer, no keys. What it says afterwards decides whether that worked.
/// `None`: a field only the pointer and the keys can fill.
pub fn set_at(pt: (f64, f64), to: To) -> Result<Option<String>, String> {
    MacAx::trusted()?;
    set_in(element_at(pt), pt, to)
}

fn set_in(el: Option<Owned>, pt: (f64, f64), to: To) -> Result<Option<String>, String> {
    let el = el.ok_or_else(|| format!("No element under {:.0},{:.0}.", pt.0, pt.1))?;
    let To::Text(t) = to else { return set_on(el, to).map(Some) };
    let Some(c) = nearest(&el, |_, r| TEXT_FIELDS.contains(&r) || r == "AXPopUpButton") else {
        // «to 40» for a slider
        return match To::parse(&t) {
            Ok(to) if !matches!(to, To::Text(_)) => set_on(el, to).map(Some),
            _ => Err(format!("{} under the point is no text field or pop-up list; click it instead.", attr_string(el.0, "AXRole").unwrap_or_default())),
        };
    };
    unsafe { AXUIElementSetMessagingTimeout(c.0, AX_TIMEOUT_S) };
    if attr_bool(c.0, "AXEnabled") == Some(false) {
        return Err("It is disabled.".into());
    }
    let web = describe(c.0).in_web;
    if attr_string(c.0, "AXRole").as_deref() == Some("AXPopUpButton") {
        if web {
            return Err("A page's list does not open this way: click it and choose the item on a fresh frame.".into());
        }
        return choose(&c, &t).map(Some);
    }
    fill(&c, &t, web)
}

/// The text goes in over a selection, as if typed. Written into `AXValue` it only shows:
/// a search field, a combo box and SwiftUI do not tell their program of it.
fn fill(c: &Owned, text: &str, web: bool) -> Result<Option<String>, String> {
    use core_foundation::boolean::CFBoolean;
    if is_secure(&c.0) && !crate::secret::may_type(text) {
        return Err("Refused: a password field; the engine fills in only a made-up password for a new account (<password>new</password>). Ask the person for theirs.".into());
    }
    // it answers with dots, so nothing could be compared here
    if is_secure(&c.0) {
        return Ok(None);
    }
    let role = attr_string(c.0, "AXRole").unwrap_or_default();
    let value = || attr_string(c.0, "AXValue").unwrap_or_default();
    let before = value();
    may_fill(&role, &before, text)?;
    if web {
        return Ok(None);
    }
    let there = || same_text(&value(), text);
    let done = || Ok(Some(if text.is_empty() { "the field is empty".to_string() } else { "the field has the text".into() }));
    if there() && before == text {
        return done();
    }
    set_attr(c.0, "AXFocused", CFBoolean::true_value().as_CFTypeRef());
    if !comes_to(|| attr_bool(c.0, "AXFocused") == Some(true)) {
        return Ok(None);
    }
    // a field may put its text in shape when it gets the keys
    let len = value().encode_utf16().count() as isize;
    let all = core_foundation::base::CFRange { location: 0, length: len };
    let all = Owned(unsafe { AXValueCreate(AX_RANGE, (&raw const all).cast()) });
    if all.0.is_null() {
        return Ok(None);
    }
    set_attr(c.0, "AXSelectedTextRange", all.0);
    let chosen = || len == 0 || attr_string(c.0, "AXSelectedText").is_some_and(|s| s.encode_utf16().count() as isize == len);
    if !comes_to(chosen) {
        return Ok(None);
    }
    set_attr(c.0, "AXSelectedText", CFString::new(text).as_CFTypeRef());
    if comes_to(there) {
        return done();
    }
    if value() == before {
        return Ok(None);
    }
    Err("The field did not keep the text as given; look at it before you go on.".into())
}

/// What a pop-up list shows, and its menu while it is open.
fn shown(list: &Owned) -> String {
    attr_string(list.0, "AXValue").or_else(|| attr_string(list.0, "AXTitle")).unwrap_or_default().trim().to_string()
}

fn open_menu(list: &Owned) -> Option<Owned> {
    children(list.0).into_iter().find(|k| attr_string(k.0, "AXRole").as_deref() == Some("AXMenu"))
}

/// A pop-up list opened, its item pressed. Not there: closed again, and what it has is told.
fn choose(c: &Owned, item: &str) -> Result<String, String> {
    if shown(c) == item.trim() {
        return Ok(format!("it is «{}»", item.trim()));
    }
    if !act(c.0, "AXPress") || !comes_to(|| open_menu(c).is_some_and(|m| !children(m.0).is_empty())) {
        return Err("The list did not open this way; look again, and click it if it is closed.".into());
    }
    pick(c, item)
}

/// The item of the open list pressed.
fn pick(c: &Owned, item: &str) -> Result<String, String> {
    let menu = open_menu(c).ok_or("The list closed by itself; look again.")?;
    let items = children(menu.0);
    let names: Vec<String> = items.iter().map(|i| attr_string(i.0, "AXTitle").unwrap_or_default()).collect();
    let found = item_called(&names, item).and_then(|i| if attr_bool(items[i].0, "AXEnabled") == Some(false) { Err(format!("«{}» is disabled in the list.", names[i])) } else { Ok(i) });
    let i = match found {
        Ok(i) => i,
        Err(e) => {
            act(menu.0, "AXCancel");
            let closed = comes_to(|| open_menu(c).is_none());
            return Err(if closed { e } else { format!("{} The list is still open: close it with Esc.", e) });
        }
    };
    act(items[i].0, "AXPress");
    let name = names[i].trim();
    if comes_to(|| shown(c) == name) { Ok(format!("it is «{}»", name)) } else { Err(format!("«{}» was pressed, but the list does not show it; look again.", name)) }
}

fn settable(el: AXUIElementRef, name: &str) -> bool {
    let mut yes = 0u8;
    unsafe { AXUIElementIsAttributeSettable(el, CFString::new(name).as_concrete_TypeRef(), &mut yes) == 0 && yes != 0 }
}

/// The app's answer is not asked for: a late one is not a refusal, the attribute read back tells.
fn set_attr(el: AXUIElementRef, name: &str, v: CFTypeRef) {
    unsafe { AXUIElementSetAttributeValue(el, CFString::new(name).as_concrete_TypeRef(), v) };
}

fn act(el: AXUIElementRef, name: &str) -> bool {
    !press_refused(unsafe { AXUIElementPerformAction(el, CFString::new(name).as_concrete_TypeRef()) })
}

/// `el` or what it is a part of (a label in a cell in a row), the nearest that fits.
fn nearest(el: &Owned, fits: impl Fn(AXUIElementRef, &str) -> bool) -> Option<Owned> {
    let mut at = Owned(unsafe { CFRetain(el.0) });
    for _ in 0..6 {
        let role = attr_string(at.0, "AXRole").unwrap_or_default();
        if matches!(role.as_str(), "AXWindow" | "AXWebArea") {
            return None;
        }
        if fits(at.0, &role) {
            return Some(at);
        }
        at = copy_attr(at.0, "AXParent")?;
    }
    None
}

/// Until it holds, or the time an app needs to follow is over.
fn comes_to(holds: impl Fn() -> bool) -> bool {
    let begun = std::time::Instant::now();
    while !holds() {
        if begun.elapsed() > std::time::Duration::from_millis(600) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    true
}

fn set_on(el: Owned, to: To) -> Result<String, String> {
    use core_foundation::array::CFArray;
    use core_foundation::base::CFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::number::CFNumber;
    let none = |what: &str| format!("{} under the point is no {}; click it instead.", attr_string(el.0, "AXRole").unwrap_or_default(), what);
    let flag = |on: bool| if on { CFBoolean::true_value() } else { CFBoolean::false_value() };
    match to {
        To::Value(want) => {
            let c = nearest(&el, |_, r| matches!(r, "AXSlider" | "AXIncrementor")).ok_or_else(|| none("slider or stepper"))?;
            let (before, min, max) = range(&c.0).ok_or("It does not tell its value; move it with the pointer.")?;
            if min < max && !(min..=max).contains(&want) {
                return Err(format!("It takes {} to {}, not {}.", min, max, want));
            }
            let now = || attr_f64(c.0, "AXValue").unwrap_or(before);
            let there = || set_value_words(before, now(), want, min, max).is_ok();
            if settable(c.0, "AXValue") {
                set_attr(c.0, "AXValue", CFNumber::from(want).as_CFTypeRef());
                comes_to(there);
            }
            if !there() {
                // only step by step
                let more = want > before;
                for _ in 0..100 {
                    let at = now();
                    if at == want || (at > want) == more || !act(c.0, if more { "AXIncrement" } else { "AXDecrement" }) || !comes_to(|| now() != at) {
                        break;
                    }
                }
            }
            set_value_words(before, now(), want, min, max)
        }
        To::On(on) => {
            let c = nearest(&el, |_, r| matches!(r, "AXCheckBox" | "AXRadioButton")).ok_or_else(|| none("check box or switch"))?;
            let is = || attr_int(c.0, "AXValue") == Some(i64::from(on));
            if !is() {
                act(c.0, "AXPress");
            }
            let word = if on { "on" } else { "off" };
            if comes_to(is) { Ok(format!("it is {}", word)) } else { Err(format!("It did not turn {}; look again before you click it.", word)) }
        }
        To::Open(open) => {
            let holds = |e: AXUIElementRef, r: &str| r == "AXDisclosureTriangle" || settable(e, "AXDisclosing") || settable(e, "AXExpanded");
            let c = nearest(&el, holds).ok_or_else(|| none("section that opens"))?;
            let triangle = attr_string(c.0, "AXRole").as_deref() == Some("AXDisclosureTriangle");
            let name = if settable(c.0, "AXDisclosing") { "AXDisclosing" } else { "AXExpanded" };
            let is = || if triangle { attr_int(c.0, "AXValue") == Some(i64::from(open)) } else { attr_bool(c.0, name) == Some(open) };
            if !is() {
                if triangle {
                    act(c.0, "AXPress");
                } else {
                    set_attr(c.0, name, flag(open).as_CFTypeRef());
                }
            }
            let word = if open { "open" } else { "closed" };
            if comes_to(is) { Ok(format!("it is {}", word)) } else { Err(format!("It did not become {}; it may have nothing inside, or needs a click.", word)) }
        }
        To::Selected => {
            let c = nearest(&el, |e, r| r == "AXRow" || (r == "AXCell" && settable(e, "AXSelected"))).ok_or_else(|| none("row of a list"))?;
            let is = || attr_bool(c.0, "AXSelected") == Some(true);
            // the list takes the one row in place of those selected before, as a click does
            let list = nearest(&c, |e, _| settable(e, "AXSelectedRows"));
            match &list {
                Some(l) => {
                    let one = CFArray::<CFType>::from_CFTypes(&[unsafe { CFType::wrap_under_get_rule(c.0) }]);
                    set_attr(l.0, "AXSelectedRows", one.as_CFTypeRef());
                }
                None => set_attr(c.0, "AXSelected", flag(true).as_CFTypeRef()),
            }
            if !comes_to(is) {
                return Err("It was not selected; click it instead.".into());
            }
            // keys go to it next, as after a click
            if let Some(l) = &list {
                set_attr(l.0, "AXFocused", flag(true).as_CFTypeRef());
            }
            Ok("it is selected".into())
        }
        To::Text(_) => Err(none("text field")),
    }
}

/// Is it certain that the control was not pressed? An app that opens a dialog from
/// the press often answers too late: pressing again would press twice, so whether
/// it worked is left to the effect check.
fn press_refused(err: i32) -> bool {
    ![0, AX_FAILURE, AX_NO_ANSWER].contains(&err)
}

pub struct MacAx {
    system: Owned,
    window: Option<u32>,
    pub max_depth: usize,
    pub max_nodes: usize,
    /// Apps asked to describe their pages already, by process id.
    awake: std::collections::HashSet<i32>,
}

/// The list of controls: web pages nest deeper than native windows.
const LIST_DEPTH: usize = 30;
/// A slow app gives the controls it had time for.
const LIST_TIME: std::time::Duration = std::time::Duration::from_millis(700);
/// One search for an element a check names. Longer than the list's: cut short, it answers
/// nothing, and the step's own time decides how often it is repeated.
const SEARCH_TIME: std::time::Duration = std::time::Duration::from_millis(1500);

/// Does any of it show? Without a frame or a view there is nothing to judge by.
fn in_view(r: Option<Rect>, view: Option<Rect>) -> bool {
    let (Some(r), Some(v)) = (r, view) else { return true };
    let empty = r.x1 <= r.x0 || r.y1 <= r.y0;
    empty || (r.x1 > v.x0 && r.x0 < v.x1 && r.y1 > v.y0 && r.y0 < v.y1)
}

/// The part of `view` inside `area`.
fn narrower(view: Option<Rect>, area: Option<Rect>) -> Option<Rect> {
    let (Some(v), Some(a)) = (view, area) else { return view.or(area) };
    let r = Rect::new(v.x0.max(a.x0), v.y0.max(a.y0), v.x1.min(a.x1), v.y1.min(a.y1));
    (r.x1 > r.x0 && r.y1 > r.y0).then_some(r).or(view)
}

/// A page describes itself within this, or the round goes on without it. Electron apps
/// take 2 s the first time [measured], a browser or an app asked before 0.1 s.
const WAKE_TIME: std::time::Duration = std::time::Duration::from_millis(2600);

/// What asks a Chromium app to describe its pages; `None` for other apps.
fn chromium(pid: i32) -> Option<&'static str> {
    let app = objc2_app_kit::NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
    let path = app.bundleURL()?.path()?.to_string();
    let parts = std::fs::read_dir(std::path::Path::new(&path).join("Contents/Frameworks")).ok()?;
    let names: Vec<String> = parts.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect();
    if names.iter().any(|n| n == "Electron Framework.framework") {
        return Some("AXManualAccessibility");
    }
    // a browser keeps its page processes inside its own framework
    let engine = |n: &String| {
        let versions = std::path::Path::new(&path).join("Contents/Frameworks").join(n).join("Versions");
        let renderer = |v: std::fs::DirEntry| std::fs::read_dir(v.path().join("Helpers")).is_ok_and(|d| d.flatten().any(|e| e.file_name().to_string_lossy().contains("(Renderer)")));
        std::fs::read_dir(versions).is_ok_and(|d| d.flatten().any(renderer))
    };
    names.iter().any(engine).then_some("AXEnhancedUserInterface")
}

/// Controls that, without a name of their own, are called by the words or the picture in
/// them: a file's row, a card, a shape or a layout in a gallery.
const NAMED_BY_INSIDE: &[&str] = &["AXRow", "AXCell", "AXLink", "AXButton", "AXMenuButton", "AXRadioButton", "AXCheckBox", "AXMenuItem", "AXTab"];

/// The first words inside a nameless control.
fn text_inside(el: &impl Reads) -> Option<String> {
    let mut queue: VecDeque<(Owned, usize)> = el.kids().into_iter().map(|c| (c, 1)).collect();
    let mut seen = 0;
    while let Some((c, depth)) = queue.pop_front() {
        seen += 1;
        if seen > 12 {
            return None;
        }
        // a password field's text is not asked for at all
        let a = Attrs::read(c.0, &["AXSubrole", "AXTitle", "AXDescription", "AXHelp", "AXChildren"]);
        let secure = is_secure(&a);
        let said = ["AXTitle", "AXValue", "AXDescription", "AXHelp"].iter().filter(|n| **n != "AXValue" || !secure).find_map(|n| a.string(n).filter(|t| !t.trim().is_empty()));
        if said.is_some() {
            return said;
        }
        if depth < 4 {
            queue.extend(a.kids().into_iter().map(|k| (k, depth + 1)));
        }
    }
    None
}

/// Is there a page in the window with something in it? Looked for no longer than `until`:
/// a busy app takes its time over every one of these elements.
fn page_described(win: Owned, until: std::time::Instant) -> bool {
    let mut queue = VecDeque::from([(win, 0usize)]);
    let mut seen = 0;
    while let Some((el, depth)) = queue.pop_front() {
        seen += 1;
        if seen > 400 || std::time::Instant::now() > until {
            break;
        }
        let kids = children(el.0);
        if !kids.is_empty() && attr_string(el.0, "AXRole").as_deref() == Some("AXWebArea") {
            return true;
        }
        if depth < LIST_DEPTH {
            queue.extend(kids.into_iter().map(|k| (k, depth + 1)));
        }
    }
    false
}

/// `--controls-count BUNDLE…`: how many controls the engine sees in a running app's
/// window, by role, before and after `wake`. Names and texts are not printed.
pub fn count_controls(bundles: &[String]) -> i32 {
    if let Err(e) = MacAx::trusted() {
        eprintln!("{}", e);
        return 1;
    }
    let mut ax = MacAx::new();
    for b in bundles {
        let apps = objc2_app_kit::NSRunningApplication::runningApplicationsWithBundleIdentifier(&objc2_foundation::NSString::from_str(b));
        let Some(pid) = apps.iter().next().map(|a| a.processIdentifier()) else {
            println!("{}: not running", b);
            continue;
        };
        let app = Owned(unsafe { AXUIElementCreateApplication(pid) });
        unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
        for step in ["before", "after"] {
            let t = std::time::Instant::now();
            if step == "after" {
                ax.wake(app.0);
            }
            let woke = t.elapsed().as_millis();
            let Some(win) = copy_attr(app.0, "AXFocusedWindow").or_else(|| copy_attr(app.0, "AXMainWindow")) else {
                println!("{} {}: no window", b, step);
                continue;
            };
            let t = std::time::Instant::now();
            let mut roots = if menu_owner() == Some(pid) { open_menus(app.0) } else { vec![] };
            roots.push(win);
            let l = ax.list(roots, 150);
            let mut roles = std::collections::BTreeMap::new();
            l.items.iter().for_each(|e| *roles.entry(e.role.as_str()).or_insert(0) += 1);
            let unnamed = l.items.iter().filter(|e| e.title.is_empty()).count();
            // two builds that see the same list print the same mark, with no names shown
            let mark = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                l.items.iter().for_each(|e| (&e.role, &e.title, &e.state, [e.frame.x0, e.frame.y0, e.frame.x1, e.frame.y1].map(|v| v.round() as i64)).hash(&mut h));
                h.finish() & 0xffff_ffff
            };
            println!("{} {}: {} controls{}, {} without a name, woke in {} ms, listed in {} ms, list {:08x}, {:?}", b, step, l.items.len(), if l.more { " and more" } else { "" }, unnamed, woke, t.elapsed().as_millis(), mark, roles);
        }
    }
    0
}

/// One element as the same one, whatever reference to it was given.
struct Same(CFTypeRef);
impl PartialEq for Same {
    fn eq(&self, o: &Self) -> bool {
        unsafe { core_foundation::base::CFEqual(self.0, o.0) != 0 }
    }
}
impl Eq for Same {}
impl std::hash::Hash for Same {
    fn hash<H: std::hash::Hasher>(&self, h: &mut H) {
        unsafe { core_foundation::base::CFHash(self.0) }.hash(h)
    }
}

/// A table's or an outline's children without the rows scrolled away, when it tells which
/// rows show: a long list is then not read row by row to find that out. The rest of its
/// children (columns, a header) stay, in their order.
fn shown_rows(list: AXUIElementRef, kids: Vec<Owned>) -> Vec<Owned> {
    let rows = |name| match try_attr(list, name) {
        Ok(Some(a)) => Some(items(a)),
        _ => None,
    };
    let Some(shown) = rows("AXVisibleRows") else { return kids };
    let Some(all) = rows("AXRows") else { return kids };
    let shown: std::collections::HashSet<Same> = shown.iter().map(|r| Same(r.0)).collect();
    let all: std::collections::HashSet<Same> = all.iter().map(|r| Same(r.0)).collect();
    kids.into_iter().filter(|k| !all.contains(&Same(k.0)) || shown.contains(&Same(k.0))).collect()
}

/// The process whose menu is open on the screen: a menu's window lies on the menu level
/// (`kCGPopUpMenuWindowLevel`), over all ordinary windows. Our own are not counted.
fn menu_owner() -> Option<i32> {
    use core_foundation::base::CFType;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::number::CFNumber;
    use core_graphics::window as cw;
    const MENU_LEVEL: i64 = 101;
    let all = crate::desktop::list(cw::kCGWindowListOptionOnScreenOnly | cw::kCGWindowListExcludeDesktopElements, cw::kCGNullWindowID)?;
    let own = std::process::id() as i64;
    all.iter().find_map(|w| {
        let w: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_get_rule(*w as CFDictionaryRef) };
        let n = |key| w.find(unsafe { CFString::wrap_under_get_rule(key) }).and_then(|v| v.downcast::<CFNumber>()?.to_i64());
        let (layer, pid) = unsafe { (n(cw::kCGWindowLayer), n(cw::kCGWindowOwnerPID)) };
        pid.filter(|p| layer == Some(MENU_LEVEL) && *p != own).map(|p| p as i32)
    })
}

/// The menus open in an app: a context menu hangs off the application itself, a menu of
/// the menu bar (or of an icon in it) off its title while that is selected. A list's menu
/// is inside the window, and listed with it.
fn open_menus(app: AXUIElementRef) -> Vec<Owned> {
    let role = |a: &Attrs| a.string("AXRole").unwrap_or_default();
    let mut out = Vec::new();
    for c in children(app) {
        let a = Attrs::read(c.0, &["AXRole", "AXChildren"]);
        match role(&a).as_str() {
            "AXMenu" => out.push(c),
            "AXMenuBar" | "AXExtrasMenuBar" => {
                for item in a.kids() {
                    let i = Attrs::read(item.0, &["AXSelected", "AXChildren"]);
                    if i.boolean("AXSelected") == Some(true) {
                        out.extend(i.kids().into_iter().filter(|m| attr_string(m.0, "AXRole").as_deref() == Some("AXMenu")));
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// What the list of controls is read from: the menu open on the screen, if there is one,
/// then the focused window of the app in front, or the app itself when it has none.
/// A forbidden app's menu is left out like its window.
fn roots(front: AXUIElementRef) -> Vec<Owned> {
    let owner = menu_owner().filter(|pid| bundle_of(*pid).is_none_or(|b| crate::forbidden::name(&b).is_none())).map(|pid| {
        let app = Owned(unsafe { AXUIElementCreateApplication(pid) });
        unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
        app
    });
    let mut roots = owner.as_ref().map(|a| open_menus(a.0)).unwrap_or_default();
    // while a menu of the menu bar is open, the system may name another process as the one in front
    let window = copy_attr(front, "AXFocusedWindow").or_else(|| owner.as_ref().and_then(|a| copy_attr(a.0, "AXFocusedWindow")));
    roots.push(window.unwrap_or(Owned(unsafe { CFRetain(front) })));
    roots
}

fn text_range(v: &Owned) -> Option<core_foundation::base::CFRange> {
    let mut r = core_foundation::base::CFRange { location: 0, length: 0 };
    unsafe { AXValueGetValue(v.0, AX_RANGE, (&raw mut r).cast()) }.then_some(r)
}

fn caret_to(field: &Owned, pt: (f64, f64)) -> bool {
    if attr_int(field.0, "AXNumberOfCharacters") == Some(0) {
        return true;
    }
    let at = core_graphics::geometry::CGPoint::new(pt.0, pt.1);
    let at = Owned(unsafe { AXValueCreate(AX_POINT, (&raw const at).cast()) });
    let mut out: CFTypeRef = std::ptr::null();
    let asked = CFString::new("AXRangeForPosition");
    if at.0.is_null() || unsafe { AXUIElementCopyParameterizedAttributeValue(field.0, asked.as_concrete_TypeRef(), at.0, &mut out) } != 0 || out.is_null() {
        return false;
    }
    let Some(letter) = text_range(&Owned(out)) else { return false };
    let caret = core_foundation::base::CFRange { location: letter.location, length: 0 };
    let caret_value = Owned(unsafe { AXValueCreate(AX_RANGE, (&raw const caret).cast()) });
    if caret_value.0.is_null() || !settable(field.0, "AXSelectedTextRange") {
        return false;
    }
    set_attr(field.0, "AXSelectedTextRange", caret_value.0);
    comes_to(|| copy_attr(field.0, "AXSelectedTextRange").and_then(|v| text_range(&v)).is_some_and(|r| r.location == caret.location && r.length == 0))
}

fn up_to(el: Owned, role: &str) -> Option<Owned> {
    let mut at = el;
    for _ in 0..LIST_DEPTH {
        if attr_string(at.0, "AXRole").as_deref() == Some(role) {
            return Some(at);
        }
        at = copy_attr(at.0, "AXParent")?;
    }
    None
}

/// The program in front. `NSWorkspace` learns of a change only while the main run loop runs, and
/// a pilot's does not: its first answer would stay for good. The process manager is asked anew.
pub fn front_pid() -> Option<i32> {
    let (mut front, mut pid) = ([0u32; 2], 0i32);
    unsafe { GetFrontProcess(&mut front) == 0 && GetProcessPID(&front, &mut pid) == 0 && pid > 0 }.then_some(pid)
}

pub fn is_active(pid: i32) -> bool {
    front_pid() == Some(pid)
}

struct Place {
    app: Owned,
    window: Option<Owned>,
}

fn same(a: &Owned, b: &Owned) -> bool {
    unsafe { core_foundation::base::CFEqual(a.0, b.0) != 0 }
}

fn within(el: &Owned, window: &Owned) -> bool {
    same(el, window) || copy_attr(el.0, "AXWindow").is_some_and(|w| same(&w, window))
}

fn deepest(window: Owned, pt: (f64, f64)) -> Option<Owned> {
    let begun = std::time::Instant::now();
    let mut best = window;
    for _ in 0..LIST_DEPTH {
        if begun.elapsed() > LIST_TIME {
            return None;
        }
        let inside = children(best.0).into_iter().find(|c| attr_frame(c.0).is_some_and(|f| f.width() > 0.0 && f.height() > 0.0 && f.contains(pt.0, pt.1)));
        let Some(next) = inside else { break };
        best = next;
    }
    Some(best)
}

impl MacAx {
    pub fn new() -> Self {
        let sys = unsafe { AXUIElementCreateSystemWide() };
        unsafe { AXUIElementSetMessagingTimeout(sys, 0.25) };
        MacAx { system: Owned(sys), window: None, max_depth: LIST_DEPTH, max_nodes: 3000, awake: Default::default() }
    }
    pub fn of_window(id: u32) -> Self {
        MacAx { window: Some(id), ..Self::new() }
    }

    pub fn spares_clipboard(&self, pt: (f64, f64)) -> Result<(), String> {
        let app = self.place()?.app;
        let mut out: AXUIElementRef = std::ptr::null();
        if unsafe { AXUIElementCopyElementAtPosition(app.0, pt.0 as f32, pt.1 as f32, &mut out) } != 0 || out.is_null() {
            return Ok(());
        }
        let el = Owned(out);
        unsafe { AXUIElementSetMessagingTimeout(el.0, AX_TIMEOUT_S) };
        match nearest(&el, |_, r| r == "AXMenuItem").filter(|i| takes_clipboard(i.0)) {
            Some(_) => Err(CLIPBOARD.into()),
            None => Ok(()),
        }
    }

    pub fn press_here(&self, pt: (f64, f64), role: &str) -> Result<(), String> {
        press_on(self.hit(pt)?, pt, role)
    }

    pub fn set_here(&self, pt: (f64, f64), to: To) -> Result<Option<String>, String> {
        set_in(self.hit(pt)?, pt, to)
    }

    pub fn click_here(&self, pt: (f64, f64)) -> Result<bool, String> {
        use core_foundation::boolean::CFBoolean;
        let el = self.hit(pt)?.ok_or_else(|| format!("Nothing of the window is under {:.0},{:.0}.", pt.0, pt.1))?;
        if let Some(field) = nearest(&el, |_, r| TEXT_FIELDS.contains(&r)) {
            set_attr(field.0, "AXFocused", CFBoolean::true_value().as_CFTypeRef());
            let taken = comes_to(|| attr_bool(field.0, "AXFocused") == Some(true));
            return Ok(taken && caret_to(&field, pt));
        }
        if let Some(c) = nearest(&el, |e, r| CONTROL_ROLES.contains(&r) && action_names(e).iter().any(|a| a == "AXPress")) {
            return Ok(act(c.0, "AXPress"));
        }
        if nearest(&el, |_, r| r == "AXRow").is_some() {
            return Ok(set_on(el, To::Selected).is_ok());
        }
        Ok(false)
    }

    fn typing_goes_to(&self) -> Result<Owned, String> {
        use core_foundation::boolean::CFBoolean;
        let Place { app, window } = self.place()?;
        let window = window.ok_or("The window is not there.")?;
        let first = || copy_attr(app.0, "AXFocusedWindow").is_some_and(|w| same(&w, &window));
        if !first() {
            set_attr(window.0, "AXMain", CFBoolean::true_value().as_CFTypeRef());
            if !comes_to(first) {
                return Err("The keys of this app go to another of its windows, so nothing is typed.".into());
            }
        }
        let el = copy_attr(app.0, "AXFocusedUIElement").filter(|f| within(f, &window)).ok_or("Nothing in the window takes the keys: click a field first.")?;
        if is_secure(&el.0) {
            return Err("Refused: a password field; the engine never fills it in. Ask the person to.".into());
        }
        Ok(el)
    }

    pub fn takes_keys(&self) -> Result<(), String> {
        self.typing_goes_to().map(|_| ())
    }

    pub fn select_all(&self) -> Result<(), String> {
        let el = self.typing_goes_to()?;
        let len = attr_int(el.0, "AXNumberOfCharacters").unwrap_or_else(|| attr_string(el.0, "AXValue").map_or(0, |v| v.encode_utf16().count() as i64));
        let all = core_foundation::base::CFRange { location: 0, length: len as isize };
        let all = Owned(unsafe { AXValueCreate(AX_RANGE, (&raw const all).cast()) });
        if !all.0.is_null() && settable(el.0, "AXSelectedTextRange") {
            set_attr(el.0, "AXSelectedTextRange", all.0);
            let chosen = || attr_string(el.0, "AXSelectedText").map_or(0, |s| s.encode_utf16().count() as i64);
            if comes_to(|| chosen() == len) {
                return Ok(());
            }
        }
        Err("Everything cannot be selected here without bringing the window to the front.".into())
    }

    pub fn scroll_here(&self, pt: (f64, f64), dy: i32, dx: i32) -> Result<(), String> {
        use core_foundation::number::CFNumber;
        let el = self.hit(pt)?.ok_or("Nothing of the window is under the point.")?;
        let area = up_to(el, "AXScrollArea").ok_or("Nothing under the point scrolls without bringing the window to the front.")?;
        let view = attr_frame(area.0).ok_or("The scrolled area does not tell its place.")?;
        let contents = copy_attr(area.0, "AXContents").map(items).unwrap_or_default();
        let whole = contents.first().and_then(|c| attr_frame(c.0)).ok_or("The scrolled area does not tell its size.")?;
        for (by, bar, room) in [(dy, "AXVerticalScrollBar", whole.height() - view.height()), (dx, "AXHorizontalScrollBar", whole.width() - view.width())] {
            if by == 0 {
                continue;
            }
            let bar = copy_attr(area.0, bar).filter(|b| room > 1.0 && settable(b.0, "AXValue")).ok_or("It does not scroll that way here.")?;
            let now = attr_f64(bar.0, "AXValue").unwrap_or(0.0);
            let want = super::background::scrolled(now, by as f64, room);
            set_attr(bar.0, "AXValue", CFNumber::from(want).as_CFTypeRef());
            if (want - now).abs() > 0.001 && !comes_to(|| attr_f64(bar.0, "AXValue") != Some(now)) {
                return Err("It did not scroll.".into());
            }
        }
        Ok(())
    }

    fn place(&self) -> Result<Place, String> {
        let Some(id) = self.window else {
            // the system now and then does not tell it: the program in front is asked for by itself
            let front = || {
                let app = Owned(unsafe { AXUIElementCreateApplication(front_pid()?) });
                unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
                Some(app)
            };
            let app = copy_attr(self.system.0, "AXFocusedApplication").or_else(front).ok_or("No focused application.")?;
            let window = copy_attr(app.0, "AXFocusedWindow");
            return Ok(Place { app, window });
        };
        let w = super::background::shown(id)?;
        let app = Owned(unsafe { AXUIElementCreateApplication(w.pid) });
        unsafe { AXUIElementSetMessagingTimeout(app.0, AX_TIMEOUT_S) };
        let all = copy_attr(app.0, "AXWindows").map(items).unwrap_or_default();
        let known: Vec<(String, Option<Rect>)> = all.iter().map(|e| (attr_string(e.0, "AXTitle").unwrap_or_default(), attr_frame(e.0))).collect();
        let i = super::background::same_window(&w, &known).ok_or_else(|| format!("Accessibility does not show the window «{}» of {}.", w.title, w.app))?;
        Ok(Place { app, window: all.into_iter().nth(i) })
    }

    fn hit(&self, pt: (f64, f64)) -> Result<Option<Owned>, String> {
        if self.window.is_none() {
            return Ok(element_at(pt));
        }
        let Place { app, window } = self.place()?;
        let Some(window) = window.filter(|w| attr_frame(w.0).is_none_or(|f| f.contains(pt.0, pt.1))) else { return Ok(None) };
        let mut out: AXUIElementRef = std::ptr::null();
        if unsafe { AXUIElementCopyElementAtPosition(app.0, pt.0 as f32, pt.1 as f32, &mut out) } == 0 && !out.is_null() {
            let el = Owned(out);
            unsafe { AXUIElementSetMessagingTimeout(el.0, AX_TIMEOUT_S) };
            if within(&el, &window) {
                return Ok(Some(el));
            }
        }
        Ok(deepest(window, pt))
    }

    /// Controls under each of `roots` in turn, breadth first: an open menu, then the window.
    fn list(&self, roots: Vec<Owned>, limit: usize) -> Listing {
        let begun = std::time::Instant::now();
        let (mut seen, mut out, mut more) = (0usize, Vec::<AxElement>::new(), false);
        'roots: for root in roots {
            // what an earlier root listed is not listed again
            let before = out.len();
            // what can be seen of each branch: the window, then the scroll areas in it
            let window = attr_frame(root.0);
            let mut queue: VecDeque<(Owned, usize, Option<Rect>, bool, std::rc::Rc<str>)> = VecDeque::from([(root, 0, window, false, std::rc::Rc::from(""))]);
            while let Some((el, depth, mut view, in_row, inside)) = queue.pop_front() {
                seen += 1;
                if seen > self.max_nodes || out.len() >= limit || begun.elapsed() > LIST_TIME {
                    more = true;
                    break 'roots;
                }
                let mut a = Attrs::read(el.0, SHAPE);
                let role = a.string("AXRole").unwrap_or_default();
                let frame = a.frame();
                // scrolled away: not listed, and a long list's rows are not looked into
                if matches!(role.as_str(), "AXRow" | "AXCell") && !in_view(frame, view) {
                    continue;
                }
                match role.as_str() {
                    "AXScrollArea" => view = narrower(view, frame),
                    // these open over the window and beyond its edges
                    "AXMenu" | "AXPopover" | "AXSheet" => view = None,
                    _ => {}
                }
                // a named group, toolbar or pane: what the controls in it are in
                let mut kids_in = inside.clone();
                if GROUP_ROLES.contains(&role.as_str()) {
                    a.more(&["AXTitle", "AXDescription"]);
                    if let Some(name) = ["AXTitle", "AXDescription"].iter().find_map(|n| a.string(n).filter(|t| !t.trim().is_empty())) {
                        kids_in = std::rc::Rc::from(short_title(&name).as_str());
                    }
                }
                if CONTROL_ROLES.contains(&role.as_str()) {
                    a.more(SAID);
                    a.more(said_too(&role, TEXT_FIELDS.contains(&role.as_str()) || is_secure(&a)));
                    let title = name_of(&a, &role)
                        .or_else(|| {
                            // a cell's row says it already
                            let holds = NAMED_BY_INSIDE.contains(&role.as_str()) && !(role == "AXCell" && in_row);
                            holds.then(|| text_inside(&a)).flatten()
                        })
                        .map(|t| short_title(&t))
                        .unwrap_or_default();
                    // a list's nameless rows and cells only take the place of what has a name
                    let blank = title.is_empty() && matches!(role.as_str(), "AXRow" | "AXCell");
                    if let Some(frame) = frame.filter(|r| r.x1 - r.x0 >= 2.0 && r.y1 - r.y0 >= 2.0 && in_view(Some(*r), view)) {
                        let state = state(&a, &role);
                        // a list named by what it shows says it once
                        let state = if state == title { String::new() } else { state };
                        let e = AxElement { role: role.clone(), title, state, frame, inside: inside.to_string(), id: attr_string(el.0, "AXIdentifier").unwrap_or_default() };
                        if !blank && !out[..before].iter().any(|o| o.role == e.role && o.title == e.title && o.frame == e.frame) {
                            out.push(e);
                        }
                    }
                }
                // a closed submenu's items are there too, but not on the screen
                let shut = role == "AXMenuItem" && a.boolean("AXSelected") != Some(true);
                if depth < LIST_DEPTH && !shut {
                    let kids = a.kids();
                    let kids = if matches!(role.as_str(), "AXTable" | "AXOutline") { shown_rows(el.0, kids) } else { kids };
                    for c in kids {
                        queue.push_back((c, depth + 1, view, in_row || role == "AXRow", kids_in.clone()));
                    }
                }
            }
        }
        let took = begun.elapsed();
        if took > LIST_TIME {
            eprintln!("controls: {} listed in {} ms, cut by time", out.len(), took.as_millis());
        } else if took > LIST_TIME / 3 {
            eprintln!("controls: {} listed in {} ms", out.len(), took.as_millis());
        }
        Listing { items: out, more, ..Default::default() }
    }

    /// Chromium (Chrome, Opera, Electron apps) describes its pages only when asked:
    /// without it the window is a picture with no controls. Asked once per process.
    fn wake(&mut self, app: AXUIElementRef) {
        let mut pid = 0i32;
        if unsafe { AXUIElementGetPid(app, &mut pid) } != 0 || !self.awake.insert(pid) {
            return;
        }
        let Some(ask) = chromium(pid) else { return };
        use core_foundation::boolean::CFBoolean;
        unsafe { AXUIElementSetAttributeValue(app, CFString::new(ask).as_concrete_TypeRef(), CFBoolean::true_value().as_CFTypeRef()) };
        // the page is described by another process: until it is there
        let until = std::time::Instant::now() + WAKE_TIME;
        while std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let Some(win) = copy_attr(app, "AXFocusedWindow") else { return };
            if page_described(win, until) {
                return;
            }
        }
    }

    fn trusted() -> Result<(), String> {
        if unsafe { AXIsProcessTrusted() } {
            Ok(())
        } else {
            Err("Accessibility is not granted, AX checks are unavailable.".into())
        }
    }
}

impl Default for MacAx {
    fn default() -> Self {
        Self::new()
    }
}

// The system-wide element is a CF object usable from any thread.
unsafe impl Send for MacAx {}

/// Does the element go by the name asked for? What it says of itself counts, and the name
/// the list of controls gives it: a name copied from the list is found again.
fn named_so(a: &Attrs, role: &str, q: &AxQuery) -> bool {
    if q.title.is_none() {
        return true;
    }
    let secure = is_secure(a);
    if ["AXTitle", "AXDescription", "AXValue"].iter().filter(|n| **n != "AXValue" || !secure).any(|n| a.string(n).is_some_and(|t| q.name_fits(&t))) {
        return true;
    }
    name_of(a, role).or_else(|| NAMED_BY_INSIDE.contains(&role).then(|| text_inside(a)).flatten()).is_some_and(|t| q.name_fits(&t))
}

impl MacAx {
    /// Bounded search; missing enabled state cannot prove absence or readiness.
    fn search(&mut self, q: &AxQuery, enabled: Option<bool>) -> Result<Found, String> {
        Self::trusted()?;
        let Place { app, window } = self.place()?;
        let root = window.unwrap_or(Owned(unsafe { CFRetain(app.0) }));
        let mut queue: VecDeque<(Owned, usize)> = VecDeque::new();
        queue.push_back((root, 0));
        let begun = std::time::Instant::now();
        let mut seen = 0usize;
        let mut whole = true;
        while let Some((el, depth)) = queue.pop_front() {
            seen += 1;
            if seen > self.max_nodes || begun.elapsed() > SEARCH_TIME {
                whole = false;
                break;
            }
            let mut a = Attrs::read(el.0, &["AXRole", "AXSubrole", "AXChildren"]);
            let role = a.string("AXRole").unwrap_or_default();
            // names are asked only of what can be it: most of a window is something else
            if q.role.as_ref().is_none_or(|r| role.eq_ignore_ascii_case(r)) {
                a.more(SAID);
                a.more(if is_secure(&a) { &["AXTitleUIElement", "AXIdentifier"] } else { &["AXTitleUIElement", "AXIdentifier", "AXValue"] });
                if q.id_fits(&a.string("AXIdentifier").unwrap_or_default()) && named_so(&a, &role, q) {
                    let inside = if q.inside.is_some() { describe(el.0).inside } else { String::new() };
                    if q.inside.is_some() && inside.is_empty() { whole = false; }
                    if q.inside_fits(&inside) {
                        match (enabled, a.boolean("AXEnabled")) {
                            (None, _) => return Ok(Found::Yes),
                            (Some(want), Some(now)) if now == want => return Ok(Found::Yes),
                            (Some(_), None) => whole = false,
                            _ => {}
                        }
                    }
                }
            }
            whole &= !a.lost;
            let kids = a.kids();
            if depth < self.max_depth {
                queue.extend(kids.into_iter().map(|c| (c, depth + 1)));
            } else {
                whole &= kids.is_empty();
            }
        }
        Ok(Found::new(false, whole))
    }
}

impl AxProbe for MacAx {
    fn snapshot(&mut self) -> Result<AxSnapshot, String> {
        Self::trusted()?;
        let mut s = AxSnapshot::default();
        let place = if self.window.is_some() { Some(self.place()?) } else { self.place().ok() };
        if self.window.is_none() {
            if let Some((bundle, name)) = crate::desktop::frontmost_app() {
                s.bundle = bundle;
                s.app = name;
            }
        }
        if let Some(Place { app, window }) = &place {
            self.wake(app.0);
            if s.app.is_empty() {
                s.app = attr_string(app.0, "AXTitle").unwrap_or_default();
            }
            // lsappinfo said nothing: ask the system for the bundle id of the focused app's process
            if s.bundle.is_empty() {
                let mut pid = 0i32;
                if unsafe { AXUIElementGetPid(app.0, &mut pid) } == 0 {
                    s.bundle = bundle_of(pid).unwrap_or_default();
                }
            }
            if let Some(win) = window {
                s.window_title = attr_string(win.0, "AXTitle").unwrap_or_default();
                let kids = children(win.0);
                let sheet_el = kids.iter().find(|c| attr_string(c.0, "AXRole").as_deref() == Some("AXSheet"));
                let sheet = sheet_el.is_some();
                // Return presses the sheet's default button when a sheet is up
                let title = |b: Owned| attr_string(b.0, "AXTitle").filter(|t| !t.is_empty()).or_else(|| attr_string(b.0, "AXDescription")).unwrap_or_default();
                s.default_button = sheet_el.and_then(|sh| copy_attr(sh.0, "AXDefaultButton")).or_else(|| copy_attr(win.0, "AXDefaultButton")).map(title).unwrap_or_default();
                s.document = attr_string(win.0, "AXDocument").map(|d| file_path(&d)).unwrap_or_default();
                let sub = attr_string(win.0, "AXSubrole").unwrap_or_default();
                s.window_kind = if sheet {
                    "sheet".into()
                } else if sub == "AXDialog" || sub == "AXSystemDialog" {
                    "dialog".into()
                } else {
                    sub
                };
            }
        }
        let focused = match (self.window, &place) {
            (None, _) => copy_attr(self.system.0, "AXFocusedUIElement"),
            (_, Some(Place { app, window: Some(win) })) => copy_attr(app.0, "AXFocusedUIElement").filter(|f| within(f, win)),
            _ => None,
        };
        if let Some(f) = focused {
            s.focused_role = attr_string(f.0, "AXRole").unwrap_or_default();
            s.focused_title = attr_string(f.0, "AXTitle")
                .filter(|t| !t.is_empty())
                .or_else(|| attr_string(f.0, "AXValue"))
                .or_else(|| attr_string(f.0, "AXDescription"))
                .unwrap_or_default();
            s.focused_frame = attr_frame(f.0);
            if s.document.is_empty() && s.bundle == "com.apple.finder" {
                // Finder does not name a window's folder; its items do
                s.document = folder_of_view(f.0).unwrap_or_default();
            }
            let secure = is_secure(&f.0);
            s.secure_field = secure;
            if s.text_role() && !secure {
                s.focused_value = attr_string(f.0, "AXValue");
            }
        }
        Ok(s)
    }

    fn elements(&mut self, limit: usize) -> Result<Listing, String> {
        Self::trusted()?;
        let Place { app, window } = self.place()?;
        let roots = match (self.window, window) {
            (Some(_), Some(window)) => {
                let mut roots = open_menus(app.0);
                roots.push(window);
                roots
            }
            _ => roots(app.0),
        };
        Ok(self.list(roots, limit))
    }

    fn element_at(&mut self, pt: (f64, f64)) -> Result<Option<AxHit>, String> {
        Self::trusted()?;
        Ok(self.hit(pt)?.map(|el| describe(el.0)))
    }

    fn is_under(&mut self, q: &AxQuery, pt: (f64, f64)) -> bool {
        const UP: usize = 8;
        const NODES: usize = 400;
        let Some(hit) = self.hit(pt).ok().flatten() else { return false };
        if q.title.is_none() && q.id.is_none() { return false; }
        // named as the list names it
        let is = |el: AXUIElementRef| {
            let mut a = Attrs::read(el, &["AXRole", "AXSubrole"]);
            let role = a.string("AXRole").unwrap_or_default();
            if !q.role.as_ref().is_none_or(|r| role.eq_ignore_ascii_case(r)) {
                return (false, role);
            }
            a.more(SAID);
            a.more(said_too(&role, TEXT_FIELDS.contains(&role.as_str()) || is_secure(&a)));
            let inside = || NAMED_BY_INSIDE.contains(&role.as_str()).then(|| text_inside(&a)).flatten();
            {
                let mut h = describe(el);
                h.title = name_of(&a, &role).or_else(inside).unwrap_or_default();
                (q.fits(&h), role)
            }
        };
        // a picture or a text deep in the control
        let mut up = copy_attr(hit.0, "AXParent");
        for _ in 0..UP {
            let Some(p) = up else { break };
            let (it_is, role) = is(p.0);
            if it_is {
                return true;
            }
            if matches!(role.as_str(), "AXWebArea" | "AXWindow") {
                break;
            }
            up = copy_attr(p.0, "AXParent");
        }
        // the page or pane was hit: the control is in it. What covers a control does not hold it
        let begun = std::time::Instant::now();
        let mut queue = VecDeque::from([hit]);
        for _ in 0..NODES {
            let Some(el) = queue.pop_front().filter(|_| begun.elapsed() < LIST_TIME) else { break };
            let there = attr_frame(el.0).filter(|f| f.width() > 0.0 && f.height() > 0.0).map(|f| f.contains(pt.0, pt.1));
            if there == Some(false) {
                continue;
            }
            if there == Some(true) && is(el.0).0 {
                return true;
            }
            queue.extend(children(el.0));
        }
        false
    }

    fn has_element(&mut self, q: &AxQuery) -> Result<Found, String> {
        self.search(q, None)
    }

    fn has_enabled(&mut self, q: &AxQuery, enabled: bool) -> Result<Found, String> {
        self.search(q, Some(enabled))
    }

}

// ---------- OCR with Vision ----------

use objc2::encode::{Encoding, RefEncode};
use objc2::rc::{Allocated, Retained};
use objc2::runtime::{AnyClass, AnyObject};
use objc2::msg_send;
use objc2_foundation::{NSArray, NSDictionary, NSString};

#[repr(C)]
pub struct CGImageOpaque {
    _p: [u8; 0],
}
unsafe impl RefEncode for CGImageOpaque {
    const ENCODING_REF: Encoding = Encoding::Pointer(&Encoding::Struct("CGImage", &[]));
}

#[link(name = "Vision", kind = "framework")]
extern "C" {
    static VNImageOptionCIContext: *const c_void;
}

/// Text lines Vision finds in `img`.
pub fn vision_text(img: *mut CGImageOpaque) -> Result<Vec<String>, String> {
    Ok(vision_lines(img)?.into_iter().map(|(t, _)| t).collect())
}

pub fn image_text(img: &core_graphics::image::CGImage) -> Result<Vec<String>, String> {
    use foreign_types::ForeignType;
    vision_text(img.as_ptr() as *mut CGImageOpaque)
}

/// The same with the place of each, in parts of the picture's width and height from its bottom left.
fn vision_lines(img: *mut CGImageOpaque) -> Result<Vec<(String, objc2_foundation::NSRect)>, String> {
    objc2::rc::autoreleasepool(|_| unsafe {
        let _ = std::ptr::read_volatile(&raw const VNImageOptionCIContext);
        let req_cls = AnyClass::get(c"VNRecognizeTextRequest").ok_or("Vision is unavailable.")?;
        let req: Retained<AnyObject> = msg_send![req_cls, new];
        let _: () = msg_send![&*req, setRecognitionLevel: 0isize];
        let _: () = msg_send![&*req, setUsesLanguageCorrection: true];
        let langs = NSArray::from_retained_slice(&[NSString::from_str("ru-RU"), NSString::from_str("en-US")]);
        let _: () = msg_send![&*req, setRecognitionLanguages: &*langs];
        let h_cls = AnyClass::get(c"VNImageRequestHandler").ok_or("Vision is unavailable.")?;
        let alloc: Allocated<AnyObject> = msg_send![h_cls, alloc];
        let opts = NSDictionary::<NSString, AnyObject>::new();
        let handler: Option<Retained<AnyObject>> = msg_send![alloc, initWithCGImage: img, options: &*opts];
        let handler = handler.ok_or("Vision could not take the image.")?;
        let reqs = NSArray::from_retained_slice(std::slice::from_ref(&req));
        let mut err: *mut AnyObject = std::ptr::null_mut();
        let ok: bool = msg_send![&*handler, performRequests: &*reqs, error: &mut err];
        if !ok {
            let why: Option<Retained<NSString>> = if err.is_null() { None } else { msg_send![err, localizedDescription] };
            return Err(format!("Vision text recognition failed: {}", why.map(|w| w.to_string()).unwrap_or_default()));
        }
        let results: Option<Retained<NSArray<AnyObject>>> = msg_send![&*req, results];
        let mut out = Vec::new();
        if let Some(results) = results {
            for i in 0..results.count() {
                let obs = results.objectAtIndex(i);
                let cands: Option<Retained<NSArray<AnyObject>>> = msg_send![&*obs, topCandidates: 1usize];
                if let Some(c) = cands.and_then(|c| c.firstObject()) {
                    let s: Option<Retained<NSString>> = msg_send![&*c, string];
                    if let Some(s) = s {
                        let at: objc2_foundation::NSRect = msg_send![&*obs, boundingBox];
                        out.push((s.to_string(), at));
                    }
                }
            }
        }
        Ok(out)
    })
}

/// OCR of a screen region at native resolution, on whichever display it is.
pub struct MacOcr;

impl OcrProbe for MacOcr {
    fn read(&mut self, region: Rect) -> Result<Vec<String>, String> {
        use core_graphics::geometry::{CGPoint, CGRect, CGSize};
        use foreign_types::ForeignType;
        if crate::desktop::hands_off() {
            return Err("a test does not look at the real screen".into());
        }
        let d = crate::desktop::display_at(&region);
        let b = d.bounds();
        let local = CGRect::new(&CGPoint::new(region.x0 - b.origin.x, region.y0 - b.origin.y), &CGSize::new(region.width().max(1.0), region.height().max(1.0)));
        let img = d.image_for_rect(local).ok_or("Screen recording is not granted, OCR is unavailable.")?;
        let read = || vision_text(img.as_ptr() as *mut CGImageOpaque);
        // under a heavy load it fails now and then, and the next time it does not
        read().or_else(|why| {
            eprintln!("ocr: {}", why);
            read()
        })
    }
    fn places(&mut self, picture: image::RgbImage) -> Result<Vec<super::print::Line>, String> {
        picture_places(picture)
    }
    fn window(&self) -> Option<Rect> {
        crate::desktop::front_window()
    }
}

/// The lines of text in an image file and where they are: x0, y0, x1, y1 in its pixels.
pub fn ocr_places(path: &str) -> Result<Vec<(String, [f64; 4])>, String> {
    picture_places(image::open(path).map_err(|e| e.to_string())?.to_rgb8())
}

pub fn picture_places(picture: image::RgbImage) -> Result<Vec<(String, [f64; 4])>, String> {
    use core_graphics::color_space::CGColorSpace;
    use core_graphics::data_provider::CGDataProvider;
    use core_graphics::image::CGImage;
    use foreign_types::ForeignType;
    let img = image::DynamicImage::ImageRgb8(picture).to_rgba8();
    let (w, h) = img.dimensions();
    let provider = CGDataProvider::from_buffer(std::sync::Arc::new(img.into_raw()));
    // kCGImageAlphaPremultipliedLast = 1 (RGBA, 8 bits per component)
    let cg = CGImage::new(w as usize, h as usize, 8, 32, w as usize * 4, &CGColorSpace::create_device_rgb(), 1, &provider, false, 0);
    let (w, h) = (w as f64, h as f64);
    let px = |r: objc2_foundation::NSRect| [r.origin.x * w, (1.0 - r.origin.y - r.size.height) * h, (r.origin.x + r.size.width) * w, (1.0 - r.origin.y) * h];
    Ok(vision_lines(cg.as_ptr() as *mut CGImageOpaque)?.into_iter().map(|(t, r)| (t, px(r))).collect())
}

/// `file:///Users/x/My%20Doc.txt` → `/Users/x/My Doc.txt`; anything else as it is.
fn file_path(url: &str) -> String {
    let Some(rest) = url.strip_prefix("file://") else { return url.to_string() };
    let bytes = rest.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(b) = u8::from_str_radix(&rest[i + 1..i + 3], 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let p = String::from_utf8_lossy(&out).to_string();
    if p.len() > 1 { p.trim_end_matches('/').to_string() } else { p }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs a browser of its own: FIGARO_TABS_PID, with the pages One (in front), Two, Two and Three"]
    fn a_tab_is_found_by_its_title_and_known_by_its_address() {
        let pid: i32 = std::env::var("FIGARO_TABS_PID").unwrap().parse().unwrap();
        let page = || browser_page(pid).unwrap().page;
        let start = page();
        let go = |title: &str, end: &str| show_tab(pid, None, &|t| crate::tabs::is_tab_of(t, title), &|p| p.ends_with(end));
        assert!(!go("Two - Google Chrome", "/nowhere"));
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(page(), start, "back where the person was");
        assert!(go("Two - Google Chrome", "/two-b"));
        assert!(page().ends_with("/two-b"));
        assert!(go("Three - Google Chrome", "/three"));
        assert!(page().ends_with("/three"));
        let stood = tab_stands(pid).unwrap();
        assert_eq!((stood.nth, stood.of), (3, 4));
        assert!(go("Two - Google Chrome", "/two-b"));
        let now = tab_stands(pid).unwrap();
        assert_eq!((now.window, now.nth, now.of), (stood.window, 2, 4));
        assert!(go("Three - Google Chrome", "/three"));
        assert!(!go("Four", "/four"));
        assert!(page().ends_with("/three"));
    }

    /// The tab Three is Figaro's, the others are the person's. Nothing is typed or clicked.
    #[test]
    #[ignore = "needs a browser of its own: FIGARO_TABS_PID, with the pages One (in front), Two, Two and Three"]
    fn the_persons_tabs_are_told_from_its_own() {
        let pid: i32 = std::env::var("FIGARO_TABS_PID").unwrap().parse().unwrap();
        let page = || browser_page(pid).unwrap().page;
        let go = |title: &str, end: &str| show_tab(pid, None, &|t| crate::tabs::is_tab_of(t, title), &|p| p.ends_with(end));
        let window = || format!("{} - Browser", page().rsplit('/').next().unwrap());
        let mut own = crate::tabs::Own::none();
        let next = page().replace("/one", "/next");
        let one = page();
        own.seen(&one, &window(), 1, || tab_of(pid, &one));
        for _ in 0..5 {
            assert!(go("Three", "/three"));
            let three = page();
            own.opened(&three, 1);
            let since = std::time::Instant::now();
            own.seen(&three, "Three", 1, || tab_of(pid, &three));
            println!("Three stands at {:?}, told in {} ms", own.stands_at(&three), since.elapsed().as_millis());
            assert_eq!(own.stands_at(&three).map(|s| (s.nth, s.of)), Some((3, 4)));
            // looked at after the switch, and not looked at
            assert!(go("One", "/one"));
            own.seen(&one, "One", 1, || tab_of(pid, &one));
            assert!(!own.gives_way(&next, &one, 1, || tab_of(pid, &one)));
            assert!(go("Two", "/two-a"));
            let two = page();
            assert!(!own.gives_way(&next, &two, 1, || tab_of(pid, &two)));
            assert!(go("Three", "/three"));
            assert!(own.gives_way(&next, &three, 1, || tab_of(pid, &three)));
        }
    }

    #[test]
    fn a_windows_own_buttons_are_named() {
        assert_eq!(window_button("AXCloseButton"), Some("Close window"));
        assert_eq!(window_button("AXFullScreenButton"), Some("Zoom window"));
        assert_eq!(window_button("AXSecureTextField"), None);
    }

    #[test]
    fn what_is_scrolled_away_is_not_in_view() {
        let window = Some(Rect::new(0.0, 0.0, 800.0, 600.0));
        let list = narrower(window, Some(Rect::new(200.0, 100.0, 900.0, 500.0)));
        assert_eq!(list, Some(Rect::new(200.0, 100.0, 800.0, 500.0)));
        let row = |y: f64| Some(Rect::new(200.0, y, 800.0, y + 20.0));
        assert!(in_view(row(100.0), list) && in_view(row(490.0), list));
        assert!(!in_view(row(500.0), list) && !in_view(row(5000.0), list) && !in_view(row(-40.0), list));
        // nothing known, nothing left out
        assert!(in_view(None, list) && in_view(row(5000.0), None) && in_view(Some(Rect::new(0.0, 0.0, 0.0, 0.0)), list));
    }

    #[test]
    fn states_read_as_words() {
        assert_eq!(state_words(Some(true), Some(1), None), "on");
        assert_eq!(state_words(Some(false), Some(0), None), "off, disabled");
        assert_eq!(state_words(None, None, Some(true)), "selected");
        assert_eq!(state_words(Some(true), None, Some(false)), "");
    }

    #[test]
    fn an_unanswered_press_is_not_repeated() {
        // not answered in time, unclear failure: it may have been pressed
        assert!(!press_refused(AX_NO_ANSWER) && !press_refused(AX_FAILURE) && !press_refused(0));
        // action unsupported, element gone: surely not, the pointer may click
        assert!(press_refused(-25206) && press_refused(-25202));
    }

    /// Read-only look at the real screen: what Accessibility reports under a few points.
    /// Needs Accessibility for the process running the tests; `cargo test -- --ignored ax_reads`.
    #[test]
    #[ignore]
    fn ax_reads_elements_under_points() {
        if !unsafe { AXIsProcessTrusted() } {
            eprintln!("Accessibility is not granted to this process; nothing to read.");
            return;
        }
        let mut ax = MacAx::new();
        for pt in [(18.0, 11.0), (60.0, 11.0), (300.0, 400.0), (800.0, 500.0)] {
            let t = std::time::Instant::now();
            let hit = ax.element_at(pt).unwrap();
            eprintln!(
                "{:?}: {:?} native={} in {:.1} ms",
                pt,
                hit.as_ref().map(|h| (&h.role, &h.title, h.enabled, h.pressable, h.in_web)),
                hit.as_ref().map(|h| h.native_button()).unwrap_or(false),
                t.elapsed().as_secs_f64() * 1000.0
            );
        }
    }

    /// Read-only: every control the list names is found again by that name, and how long a
    /// search through the whole front window takes. Prints counts and times, not names.
    /// `cargo test --release listed_controls -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn listed_controls_are_found_again() {
        if !unsafe { AXIsProcessTrusted() } {
            eprintln!("Accessibility is not granted to this process; nothing to read.");
            return;
        }
        let mut ax = MacAx::new();
        let all: Vec<AxElement> = ax.elements(150).unwrap().items.into_iter().filter(|e| !e.title.is_empty()).collect();
        let step = (all.len() / 25).max(1);
        let (mut lost, mut unsure, mut n) = (0, 0, 0);
        for e in all.iter().step_by(step) {
            let whole = !e.title.ends_with('…');
            let q = AxQuery { role: Some(e.role.clone()), title: Some(e.title.trim_end_matches('…').trim().into()), exact: whole, id: Some(e.id.clone()).filter(|t| !t.is_empty()), inside: Some(e.inside.clone()).filter(|t| !t.is_empty()) };
            n += 1;
            match ax.has_element(&q).unwrap() {
                Found::Yes => {}
                Found::No => lost += 1,
                Found::Unsure => unsure += 1,
            }
        }
        let t = std::time::Instant::now();
        let none = ax.has_element(&AxQuery { title: Some("no such name 7319".into()), ..Default::default() }).unwrap();
        let any_role = t.elapsed().as_millis();
        let t = std::time::Instant::now();
        let _ = ax.has_element(&AxQuery { role: Some("AXButton".into()), title: Some("no such name 7319".into()), ..Default::default() }).unwrap();
        eprintln!("{} listed, {} asked, {} not found, {} unsure; a whole search {:?} in {} ms, buttons only {} ms", all.len(), n, lost, unsure, none, any_role, t.elapsed().as_millis());
        assert_eq!(lost, 0);
    }

    /// Live: presses the Apple menu through AXPress (the engine's own `press_at`),
    /// checks that it opened and the pointer was not taken to the item, then closes it.
    /// `cargo test --release ax_press_live -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn ax_press_live_apple_menu() {
        assert!(unsafe { AXIsProcessTrusted() }, "Accessibility is not granted to this process.");
        let pt = (18.0, 11.0);
        let hit = MacAx::new().element_at(pt).unwrap().expect("nothing under the Apple menu");
        assert!(hit.native_button(), "not pressable natively: {:?}", hit);
        // a menu bar item is `AXSelected` while its menu is open; its AXMenu child exists either way
        let open = || element_at(pt).and_then(|el| attr_bool(el.0, "AXSelected")).unwrap_or(false);
        assert!(!open(), "the Apple menu is already open; close it and run again");
        // the pointer's path 0.3 s before and 0.4 s after the press, every 10 ms
        let sample = |ms: u64| {
            (0..ms / 10)
                .map(|_| {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    crate::desktop::cursor()
                })
                .collect::<Vec<_>>()
        };
        let path_len = |v: &[(f64, f64)]| v.windows(2).map(|w| ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt()).sum::<f64>();
        let before = sample(300);
        let mouse = crate::desktop::cursor();
        let t = std::time::Instant::now();
        press_at(pt, &hit.role).expect("AXPress");
        let took = t.elapsed().as_secs_f64() * 1000.0;
        let after = sample(400);
        let opened = open();
        let mouse_after = crate::desktop::cursor();
        let first_move = after.iter().position(|p| *p != mouse).map(|i| (i + 1) * 10);
        eprintln!(
            "pointer path: {:.0} pt in the 0.3 s before the press, {:.0} pt in the 0.4 s after; first change after the press at {:?} ms",
            path_len(&before),
            path_len(&after),
            first_move
        );
        // close: AXCancel on the item, then pressing it again if the menu is still open
        let mut how = "—";
        if opened {
            let cancel = CFString::new("AXCancel");
            if let Some(el) = element_at(pt) {
                if unsafe { AXUIElementPerformAction(el.0, cancel.as_concrete_TypeRef()) } == 0 {
                    how = "AXCancel";
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
            if open() {
                let _ = press_at(pt, &hit.role);
                how = "AXPress again";
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
        let still_open = open();
        eprintln!("{} pressed in {:.1} ms; menu opened {}; pointer {:?} → {:?}; closed {} ({})", hit.describe(), took, opened, mouse, mouse_after, !still_open, how);
        assert!(opened, "the menu did not open");
        // the person's hand may drift the pointer; AXPress itself must not take it to the item
        let dist = |a: (f64, f64), b: (f64, f64)| ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt();
        let jump = std::iter::once(mouse).chain(after.iter().copied()).collect::<Vec<_>>().windows(2).map(|w| dist(w[0], w[1])).fold(0.0, f64::max);
        let _ = mouse_after;
        assert!(dist(mouse, pt) < 100.0 || after.iter().all(|p| dist(*p, pt) > 100.0), "the pointer went to the pressed item");
        assert!(jump < 60.0, "the pointer jumped {:.0} pt in 10 ms", jump);
        assert!(!still_open, "the menu is still open");
    }
}
