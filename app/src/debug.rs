//! The debug mode: a page about each task, to see what the model was shown, what it
//! answered, what came of it and where the time and the tokens went.
//!
//! Off unless the person turns it on ("Who thinks" → "Debugging", or `pilot --debug`): the
//! pages keep whatever was on the screen. They stay in `debug/` of this user's support
//! folder, readable by this user only, the last `KEEP` tasks.

use crate::{tr, trf};
use serde_json::Value;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const KEEP: usize = 20;

#[derive(Default)]
struct Round {
    n: usize,
    at: f64,
    /// The screenshot's copy beside the page, its size, and whether it went with the message.
    picture: Option<(String, u64, u64)>,
    sent: String,
    /// How many characters of `sent` are instructions, not the screen.
    rules: usize,
    reply: Option<String>,
    spend: Value,
    /// What to do, how it ended, what the engine said.
    steps: Vec<(String, String, String)>,
    notes: Vec<String>,
}

struct Record {
    dir: PathBuf,
    started: Instant,
    task: String,
    planner: String,
    rounds: Vec<Round>,
    /// Done or not, what was said, seconds.
    end: Option<(bool, String, f64)>,
}

static RECORD: Mutex<Option<Record>> = Mutex::new(None);

pub fn folder() -> PathBuf {
    crate::engine::daemon::support_dir().join("debug")
}

/// The list of the recorded tasks, when there is one.
pub fn index() -> Option<PathBuf> {
    Some(folder().join("index.html")).filter(|p| p.exists())
}

/// Deletes every record.
pub fn clear() -> Result<(), String> {
    match std::fs::remove_dir_all(folder()) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
        _ => Ok(()),
    }
}

/// A task begins: recorded or not.
pub fn begin(on: bool) {
    let new = on.then(|| create(&folder())).and_then(|r| r.map_err(|e| eprintln!("debug: {}", e)).ok());
    *RECORD.lock().unwrap() = new;
}

fn create(root: &Path) -> std::io::Result<Record> {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let dir = root.join(ms.to_string());
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700))?;
    }
    let all = tasks(root);
    for old in all.iter().take(all.len().saturating_sub(KEEP)) {
        let _ = std::fs::remove_dir_all(old);
    }
    Ok(Record { dir, started: Instant::now(), task: String::new(), planner: String::new(), rounds: vec![], end: None })
}

/// The folders of the recorded tasks, the oldest first. Only our own: named by time.
fn tasks(root: &Path) -> Vec<PathBuf> {
    let named = |p: &PathBuf| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.len() == 13 && n.bytes().all(|b| b.is_ascii_digit()));
    let mut v: Vec<PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).filter(named).collect();
    v.sort();
    v
}

fn with(f: impl FnOnce(&mut Record)) {
    if let Some(r) = RECORD.lock().unwrap().as_mut() {
        f(r);
        r.save();
    }
}

/// What goes to the model. `screen` is the part of `text` about this round.
pub fn sent(n: usize, text: &str, screen: &str, frame: &Value, settle_ms: u64, observe_ms: u64) {
    crate::report::sent(text.chars().count(), settle_ms, observe_ms);
    // the engine makes it up in another process; a page may show it as typed
    if let Some(p) = crate::secret::saved() {
        crate::secret::met(&p);
    }
    with(|r| {
        // the engine writes over its screenshots, so the page keeps its own
        let name = format!("{}-{}.png", n, r.rounds.len() + 1);
        let side = |k: usize| frame["size_px"][k].as_f64().unwrap_or(0.0) as u64;
        let picture = frame["png"].as_str().filter(|p| std::fs::copy(p, r.dir.join(&name)).is_ok()).map(|_| (name.clone(), side(0), side(1)));
        let rules = text.chars().count().saturating_sub(screen.chars().count());
        r.rounds.push(Round { n, at: r.started.elapsed().as_secs_f64(), picture, sent: crate::secret::mask(text), rules, ..Default::default() });
    });
}

pub fn replied(text: &str, spend: &Value) {
    crate::report::replied(spend);
    with(|r| {
        if let Some(x) = r.rounds.last_mut() {
            (x.reply, x.spend) = (Some(crate::secret::mask(text)), spend.clone());
        }
    });
}

/// The steps as they were carried out.
pub fn ran(steps: &[Value], results: &[Value]) {
    crate::report::ran(results);
    with(|r| {
        // a password the person dictated is known only once it is typed
        r.task = crate::secret::mask(&r.task);
        r.rounds.iter_mut().for_each(|x| x.sent = crate::secret::mask(&x.sent));
        let Some(x) = r.rounds.last_mut() else { return };
        for (i, st) in steps.iter().enumerate() {
            let res = results.iter().find(|v| v["step"].as_u64() == Some(i as u64 + 1)).unwrap_or(&Value::Null);
            let s = |v: &Value| v.as_str().unwrap_or("").to_string();
            let what = match st["target"].as_str() {
                Some(t) => format!("{} ({})", s(&st["do"]), t),
                None => s(&st["do"]),
            };
            x.steps.push((crate::secret::mask(&what), s(&res["status"]), crate::secret::mask(&s(&res["message"]))));
        }
    });
}

/// The pilot's own events: the task, questions and answers, checks, the end.
pub fn event(v: &Value) {
    crate::report::event(v);
    let s = |k: &str| v[k].as_str().unwrap_or("").to_string();
    let note = match v["type"].as_str().unwrap_or("") {
        "task" => {
            return with(|r| {
                r.task = s("text");
                r.planner = [s("planner"), s("model")].into_iter().filter(|x| !x.is_empty()).collect::<Vec<_>>().join(", ");
            })
        }
        "task_done" => {
            with(|r| r.end = Some((v["ok"] == true, s("summary"), v["seconds"].as_f64().unwrap_or(0.0))));
            *RECORD.lock().unwrap() = None;
            return;
        }
        "confirm" => trf!("Asked for permission: {}", s("question")),
        "confirm_answer" => trf!("You answered: “{}”", s("heard")),
        "review" if v["allowed"] == true => trf!("Checked and allowed: {}", s("step")),
        "review" if s("why").is_empty() => trf!("The check gave no answer, asking you: {}", s("step")),
        "review" => trf!("The check held it back: {}. {}", s("step"), s("why")),
        "ask" => trf!("Asked: {}", s("question")),
        "ask_answer" if v["page_changed"] == true => tr!("The page changed: going on").into(),
        "ask_answer" => trf!("You answered: “{}”", s("heard")),
        "check" if v["refused"].is_string() => trf!("The check was not accepted: {}", s("refused")),
        "check" => tr!("It says it is done: sent to check on a fresh screenshot").into(),
        "proven" => tr!("Seen to be done by the control or the file itself: no check needed").into(),
        "retry" => trf!("The connection broke, trying again: {}", s("why")),
        "ground" if v["error"].is_string() => trf!("Did not find “{}”: {}", s("target"), s("error")),
        "ground" => trf!("Found “{}” ({}): {},{}", s("target"), s("via"), v["x"], v["y"]),
        "stopping" => trf!("Stopped: {}", s("why")),
        "waiting" if v["over"] != true => trf!("Waited until you left {}", s("app")),
        _ => return,
    };
    with(|r| {
        if let Some(x) = r.rounds.last_mut() {
            x.notes.push(note);
        }
    });
}

// ---------------------------------------------------------------- the page

/// Where a round's new tokens went: the instructions, the screenshot, all the rest (the
/// screen in words, what happened, the model's last answer, pictures it opened itself).
/// The picture is counted as Claude counts it, a token for 28×28 px, the instructions by
/// their length (measured: 43 tokens for 100 characters), so these are near, not exact.
fn parts(x: &Round) -> Option<(u64, u64, u64)> {
    let new = x.spend["input_tokens"].as_u64()?.saturating_sub(x.spend["cached_tokens"].as_u64().unwrap_or(0));
    let picture = x.picture.as_ref().map_or(0, |p| p.1.div_ceil(28) * p.2.div_ceil(28)).min(new);
    let rules = (x.rules as u64 * 43 / 100).min(new - picture);
    Some((rules, picture, new - picture - rules))
}

fn safe(t: &str) -> String {
    t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

/// One digit after the point; a comma in every language but English.
fn decimal(x: f64) -> String {
    lang::decimal(format!("{:.1}", x))
}

/// No scripts and nothing from the network: the texts come from whatever was on the screen.
const HEAD: &str = r#"<!doctype html><html lang="{LANG}"><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src 'self' file:; style-src 'unsafe-inline'"><meta name="viewport" content="width=device-width">
<style>
:root{color-scheme:light dark;--line:#d9dce1;--dim:#68707c;--card:#fff;--bg:#f4f5f7;--ok:#1a7f43;--bad:#c0352b}
@media(prefers-color-scheme:dark){:root{--line:#34383f;--dim:#9aa2ae;--card:#1d2025;--bg:#131519;--ok:#5fce8b;--bad:#ff8a80}}
body{font:15px/1.5 system-ui,sans-serif;margin:0 auto;padding:32px 20px 64px;max-width:1120px;background:var(--bg)}
h1{font-size:24px;line-height:1.3;margin:0 0 4px}h2{font-size:16px;margin:0 0 12px}p{margin:0 0 12px}
.dim{color:var(--dim)}.ok{color:var(--ok)}.bad{color:var(--bad)}
section{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:20px;margin-top:16px}
.two{display:grid;grid-template-columns:minmax(0,1fr) minmax(0,1fr);gap:20px}@media(max-width:760px){.two{grid-template-columns:minmax(0,1fr)}}
img{width:100%;border:1px solid var(--line);border-radius:8px;display:block}
table{border-collapse:collapse;width:100%;font-variant-numeric:tabular-nums}td,th{text-align:left;padding:6px 12px 6px 0;border-bottom:1px solid var(--line);vertical-align:top;font-weight:400}th{color:var(--dim)}td.n,th.n{text-align:right}
.wide{overflow-x:auto}code,pre{font:13px/1.45 ui-monospace,Menlo,Consolas,monospace;overflow-wrap:anywhere}pre{white-space:pre-wrap;margin:8px 0 0;max-height:480px;overflow:auto}
summary{cursor:pointer;margin-top:12px}li{margin-bottom:6px}ul{padding-left:18px;margin:0 0 12px}
</style>"#;

fn head() -> String {
    HEAD.replace("{LANG}", lang::now().code())
}

fn step_word(status: &str) -> (&'static str, &'static str) {
    match status {
        "succeeded" => ("ok", tr!("worked")),
        "failed" => ("bad", tr!("failed")),
        "skipped" => ("dim", tr!("skipped")),
        "interrupted" => ("bad", tr!("interrupted by you")),
        _ => ("dim", tr!("no answer")),
    }
}

impl Record {
    fn save(&self) {
        let write = || -> std::io::Result<()> {
            std::fs::write(self.dir.join("index.html"), self.page())?;
            std::fs::write(self.dir.join("title.txt"), self.title())?;
            let root = self.dir.parent().unwrap_or(Path::new("."));
            std::fs::write(root.join("index.html"), list(root))
        };
        if let Err(e) = write() {
            eprintln!("debug: {}", e);
        }
    }

    /// The line about this task in the list: how it ended, then what was asked.
    fn title(&self) -> String {
        let end = match &self.end {
            Some((true, _, s)) => trf!("done, {} s", decimal(*s)),
            Some((false, _, s)) => trf!("not done, {} s", decimal(*s)),
            None => tr!("not finished").into(),
        };
        trf!("{}\n{}, model steps: {}", self.task, end, self.rounds.len())
    }

    fn page(&self) -> String {
        let mut h = trf!("{}<title>{}</title><p><a href=\"../index.html\">All tasks</a></p><h1>{}</h1>", head(), safe(&self.task), safe(&self.task));
        h.push_str(&trf!("<p class=dim>Who thinks: {}</p>", safe(&self.planner)));
        if let Some((ok, said, s)) = &self.end {
            h.push_str(&trf!("<p><b class={}>{}</b> in {} s. {}</p>", if *ok { "ok" } else { "bad" }, if *ok { tr!("Done") } else { tr!("Not done") }, decimal(*s), safe(said)));
        }
        // where the time and the tokens went
        h += tr!("<section><h2>Usage by step</h2><div class=wide><table><tr><th>Step<th class=n>Thought, s<th class=n>Instructions ≈<th class=n>Screenshot ≈<th class=n>Screen in words and progress ≈<th class=n>From memory<th class=n>Reply</tr>");
        let mut sum = [0u64; 6];
        let row = |h: &mut String, name: &str, v: &[u64; 6]| {
            let _ = write!(h, "<tr><td>{}<td class=n>{}", name, decimal(v[0] as f64 / 1000.0));
            for x in &v[1..] {
                let _ = write!(h, "<td class=n>{}", x);
            }
            *h += "</tr>";
        };
        for x in &self.rounds {
            let Some((rules, picture, rest)) = parts(x) else { continue };
            let n = |k: &str| x.spend[k].as_u64().unwrap_or(0);
            let v = [n("planner_ms"), rules, picture, rest, n("cached_tokens"), n("output_tokens")];
            (0..6).for_each(|i| sum[i] += v[i]);
            row(&mut h, &x.n.to_string(), &v);
        }
        row(&mut h, tr!("Total"), &sum);
        h += tr!("</table></div><p class=dim style=\"margin:12px 0 0\">In tokens. “From memory” is what the model already read in earlier steps: it costs several times less than new text. The ≈ sign marks an estimate.</p></section>");
        for x in &self.rounds {
            self.round(&mut h, x);
        }
        h
    }

    fn round(&self, h: &mut String, x: &Round) {
        h.push_str(&trf!("<section><h2>Step {} <span class=dim>at {} s</span></h2><div class=two><div>", x.n, x.at.round()));
        match &x.picture {
            Some((name, w, t)) => {
                h.push_str(&trf!("<a href=\"{0}\"><img src=\"{0}\" alt=\"The screen when the step began\"></a><p class=dim>{1}×{2}</p>", name, w, t));
            }
            None => *h += tr!("<p class=dim>No screenshot</p>"),
        }
        *h += "</div><div>";
        if !x.steps.is_empty() {
            *h += "<table>";
            for (what, status, said) in &x.steps {
                let (class, word) = step_word(status);
                let _ = write!(h, "<tr><td><code>{}</code><td class={}>{}{}</tr>", safe(what), class, word, if said.is_empty() { String::new() } else { format!("<br><span class=dim>{}</span>", safe(said)) });
            }
            *h += "</table>";
        } else if x.reply.is_none() {
            *h += tr!("<p class=dim>The model did not answer</p>");
        } else {
            *h += tr!("<p class=dim>It pressed nothing</p>");
        }
        if !x.notes.is_empty() {
            *h += "<ul style=\"margin-top:12px\">";
            x.notes.iter().for_each(|n| {
                let _ = write!(h, "<li>{}", safe(n));
            });
            *h += "</ul>";
        }
        if let Some(r) = &x.reply {
            h.push_str(&trf!("<details open><summary>The model's reply</summary><pre>{}</pre></details>", safe(r)));
        }
        h.push_str(&trf!("<details><summary>What was sent to it</summary><pre>{}</pre></details></div></div></section>", safe(&x.sent)));
    }
}

fn list(root: &Path) -> String {
    let mut h = trf!("{}<title>Figaro debugging</title><h1>Debugging</h1><p class=dim>Recent tasks, newest first. They are kept only on this computer.</p><section>", head());
    for t in tasks(root).iter().rev() {
        let name = t.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Ok(text) = std::fs::read_to_string(t.join("title.txt")) else { continue };
        let (task, end) = text.rsplit_once('\n').unwrap_or((&text, ""));
        let _ = write!(h, "<p><a href=\"{}/index.html\">{}</a><br><span class=dim>{}</span></p>", name, safe(if task.trim().is_empty() { tr!("No words") } else { task }), safe(end));
    }
    h + "</section>"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_page_shows_the_round_and_lets_no_markup_in() {
        let root = std::env::temp_dir().join(format!("figaro-debug-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut r = create(&root).unwrap();
        r.task = "open <script>alert(1)</script>".into();
        r.rounds.push(Round {
            n: 1,
            picture: Some(("1-1.png".into(), 1152, 744)),
            sent: "rules screen".into(),
            rules: 800,
            reply: Some("{\"do\":\"key cmd+n\"}".into()),
            spend: json!({"input_tokens": 5000, "cached_tokens": 2566, "output_tokens": 40, "planner_ms": 1500}),
            steps: vec![("key cmd+n".into(), "failed".into(), "nothing <b>changed</b>".into())],
            ..Default::default()
        });
        // 42 × 27 patches of the picture, 800 characters of instructions, 2434 new tokens
        assert_eq!(parts(&r.rounds[0]), Some((344, 1134, 956)));
        r.save();
        let page = std::fs::read_to_string(r.dir.join("index.html")).unwrap();
        assert!(!page.contains("<script") && !page.contains("<b>changed"));
        assert!(page.contains("<html lang=\"en\">") && page.contains("failed") && page.contains("<td class=n>1134"));
        let all = std::fs::read_to_string(root.join("index.html")).unwrap();
        assert!(all.contains("&lt;script&gt;") && all.contains("not finished"));
        let ru = lang::with(true, || r.page());
        assert!(ru.contains("<html lang=\"ru\">") && ru.contains("не вышло") && ru.contains("<td class=n>1,5"));

        // old records go, what is not ours stays
        for i in 0..KEEP + 3 {
            std::fs::create_dir_all(root.join(format!("{:013}", i))).unwrap();
        }
        std::fs::create_dir_all(root.join("notes")).unwrap();
        create(&root).unwrap();
        assert_eq!(tasks(&root).len(), KEEP);
        assert!(root.join("notes").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
