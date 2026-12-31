//! Asks Claude Code and Codex how much of their limits is used. What they write down by themselves only changes while they are used in a
//! terminal. They sign in by themselves; Smooth sees percentages and times.
use smooth_core::usage::{self, Plan, Report};
use smooth_platform::ask::{talk, Next};
use smooth_platform::util;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

/// They take one or two seconds; `agy` cold-start can take ~15 seconds.
const PATIENCE: Duration = Duration::from_secs(30);
/// Seconds between two questions, and the age at which numbers are worth a new one, while somebody looks at all of them.
const AGAIN: i64 = 600;
/// The same while they are only on the bar.
const WATCH: i64 = 1800;
/// Retry interval after a transient timeout/failure.
const RETRY_WAIT: i64 = 30;
/// How long a discovered executable path stays cached before re-scanning folders.
const EXE_CACHE_SECS: u64 = 600;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    Claude,
    Codex,
    Antigravity,
}
/// How the last question went.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Outcome {
    #[default]
    None,
    Limits,
    /// It is not on this computer, or only one that is too old.
    Missing,
    Old,
    /// It did not start, or did not answer in time.
    Silent,
    /// An answer without limits in it.
    Nothing,
    /// The question counted towards the limits.
    Spent,
}
/// Who would see new numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Audience {
    Nobody,
    /// They are on the bar, among other things.
    Bar,
    /// Somebody has opened them.
    Panel,
}

struct Memory {
    /// When it was last asked, however that went.
    at: Option<i64>,
    outcome: Outcome,
    plans: Vec<Plan>,
    in_flight: bool,
}
static MEMORY: [Mutex<Memory>; 3] = [const { Mutex::new(Memory::NEW) }; 3];

struct Flight(Who);
impl Drop for Flight {
    fn drop(&mut self) {
        MEMORY[self.0 as usize].lock().unwrap().in_flight = false;
    }
}

impl Memory {
    const NEW: Memory = Memory { at: None, outcome: Outcome::None, plans: Vec::new(), in_flight: false };
    fn reset_passed(&self, now: i64) -> bool {
        self.plans.iter().any(|p| p.windows.iter().any(|w| w.resets_at > 0 && now >= w.resets_at))
    }
    /// Whether to ask now. `seen`: how old the newest numbers are, whoever they come from.
    fn due(&self, now: i64, seen: Option<i64>, by: Audience, force: bool) -> bool {
        if self.in_flight || self.outcome == Outcome::Spent {
            return false;
        }
        if force {
            return true;
        }
        let recently_asked = |secs: i64| self.at.is_some_and(|t| (0..secs).contains(&(now - t)));
        if self.outcome == Outcome::Silent {
            return !matches!(by, Audience::Nobody) && !recently_asked(RETRY_WAIT);
        }
        if self.outcome == Outcome::Limits && self.reset_passed(now) && !recently_asked(RETRY_WAIT) {
            return !matches!(by, Audience::Nobody);
        }
        let within = |time: i64| [self.at, seen].into_iter().flatten().any(|t| (0..time).contains(&(now - t)));
        match by {
            Audience::Nobody => false,
            Audience::Bar => !within(WATCH),
            Audience::Panel => !within(AGAIN),
        }
    }
    fn heard(&mut self, answer: Result<Report, Outcome>) {
        self.outcome = match answer {
            Ok(Report::Limits(p)) => {
                self.plans = vec![p];
                Outcome::Limits
            }
            Ok(Report::Plans(plans)) => {
                self.plans = plans;
                Outcome::Limits
            }
            Ok(Report::Nothing) => Outcome::Nothing,
            Ok(Report::Spent) => Outcome::Spent,
            // Preserve the last good plans across transient failures.
            Err(o) => o,
        };
    }
}

/// What is known from asking so far.
pub fn known(who: Who) -> (Option<Plan>, Outcome) {
    let m = MEMORY[who as usize].lock().unwrap();
    (m.plans.first().cloned(), m.outcome)
}
/// All plans cached from asking `who` (used for multi-group providers like Antigravity).
pub fn known_all(who: Who) -> (Vec<Plan>, Outcome) {
    let m = MEMORY[who as usize].lock().unwrap();
    (m.plans.clone(), m.outcome)
}
/// It was switched off, or somebody else has signed in: the next question is the first again. Unless questions cost something.
pub fn forget(who: Who) {
    let mut m = MEMORY[who as usize].lock().unwrap();
    if m.outcome != Outcome::Spent {
        let in_flight = m.in_flight;
        *m = Memory::NEW;
        m.in_flight = in_flight;
    }
}
/// Ask if it is time to (or immediately when `force` is true), which takes a moment. `true` if there is something new to tell.
pub fn ask(who: Who, seen: Option<i64>, by: Audience, force: bool) -> bool {
    {
        let mut m = MEMORY[who as usize].lock().unwrap();
        let now = util::now();
        if !m.due(now, seen, by, force) {
            return false;
        }
        // Nobody else asks while this one waits for the answer.
        m.at = Some(now);
        m.in_flight = true;
    }
    let _guard = Flight(who);
    let answer = match who {
        Who::Claude => cached_find(Who::Claude, find_claude).and_then(|exe| claude(&exe, &util::data_dir(), PATIENCE)),
        Who::Codex => cached_find(Who::Codex, || find_codex().ok_or(Outcome::Missing)).and_then(|exe| codex(&exe, &util::data_dir(), PATIENCE)),
        Who::Antigravity => cached_find(Who::Antigravity, || find_antigravity().ok_or(Outcome::Missing)).and_then(|exe| antigravity(&exe, &util::data_dir(), PATIENCE)),
    };
    MEMORY[who as usize].lock().unwrap().heard(answer);
    true
}

fn cached_find(who: Who, find: impl FnOnce() -> Result<PathBuf, Outcome>) -> Result<PathBuf, Outcome> {
    use std::time::Instant;
    type ExeCache = Mutex<Option<(Instant, Result<PathBuf, Outcome>)>>;
    static CACHE: [ExeCache; 3] = [const { Mutex::new(None) }; 3];
    if let Some((at, res)) = CACHE[who as usize].lock().unwrap().as_ref() {
        let fresh = at.elapsed().as_secs() < EXE_CACHE_SECS;
        let still_there = match res {
            Ok(p) => p.is_file(),
            Err(_) => true,
        };
        if fresh && still_there {
            return res.clone();
        }
    }
    let res = find();
    *CACHE[who as usize].lock().unwrap() = Some((Instant::now(), res.clone()));
    res
}

/// Claude Code answers `/usage` by itself, and that costs nothing. Anything else in its place would be a question to the model, so these go to
/// the program as they are, never through a shell. Versions without `--safe-mode` refuse to start with it, before they send anything; it also
/// keeps out hooks, plugins and servers of the user, which have no business here.
const QUESTION: [&str; 9] = ["-p", "/usage", "--output-format", "stream-json", "--verbose", "--safe-mode", "--no-session-persistence", "--tools", ""];
/// The first version with `--safe-mode`.
const OLDEST: Version = [2, 1, 169];
type Version = [u32; 3];

fn claude(exe: &Path, dir: &Path, time: Duration) -> Result<Report, Outcome> {
    let mut all = String::new();
    let done = talk(exe, &QUESTION, dir, time, None, |line| {
        all += line;
        all.push('\n');
        Next::Listen
    });
    match (usage::claude_report(&all, util::now()), done) {
        (Report::Nothing, Err(_) | Ok(false)) => Err(Outcome::Silent),
        (r, _) => Ok(r),
    }
}
/// Codex brings a server for programs like editors, which talks through its input and output, one JSON object per line.
fn codex(exe: &Path, dir: &Path, time: Duration) -> Result<Report, Outcome> {
    let hello = format!(r#"{{"id":1,"method":"initialize","params":{{"clientInfo":{{"name":"smooth","title":"Smooth","version":"{}"}},"capabilities":null}}}}"#, env!("CARGO_PKG_VERSION"));
    let mut answer = None;
    let done = talk(exe, &["app-server"], dir, time, Some(&hello), |line| {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return Next::Listen };
        // It tells news in between, which have no number.
        match v.get("id").and_then(|i| i.as_i64()) {
            Some(1) if v.get("result").is_some() => Next::Say("{\"method\":\"initialized\"}\n{\"id\":2,\"method\":\"account/rateLimits/read\"}".into()),
            Some(1 | 2) => {
                answer = Some(usage::codex_report(&v["result"], util::now()));
                Next::End
            }
            _ => Next::Listen,
        }
    });
    done.ok().and(answer).ok_or(Outcome::Silent)
}
/// Antigravity CLI prints quota groups as JSON when invoked with `usage --json`.
fn antigravity(exe: &Path, dir: &Path, time: Duration) -> Result<Report, Outcome> {
    let mut all = String::new();
    let done = talk(exe, &["usage", "--json"], dir, time, None, |line| {
        all += line;
        all.push('\n');
        Next::Listen
    });
    match (usage::antigravity_report(&all, util::now()), done) {
        (Report::Nothing, Err(_) | Ok(false)) => Err(Outcome::Silent),
        (r, _) => Ok(r),
    }
}

/// The newest Claude Code on this computer.
fn find_claude() -> Result<PathBuf, Outcome> {
    newest(claude_places(), |p| {
        let says = |what| smooth_platform::wins::says(&p.to_string_lossy(), what);
        // The Claude app is called `claude.exe` too, and would open a window.
        says("ProductName").filter(|n| n == "Claude Code").and_then(|_| version(&says("ProductVersion")?))
    })
}
fn newest(all: Vec<PathBuf>, about: impl Fn(&Path) -> Option<Version>) -> Result<PathBuf, Outcome> {
    let (v, p) = all.into_iter().filter_map(|p| Some((about(&p)?, p))).max_by_key(|x| x.0).ok_or(Outcome::Missing)?;
    if v >= OLDEST {
        Ok(p)
    } else {
        Err(Outcome::Old)
    }
}
fn version(s: &str) -> Option<Version> {
    let mut n = s.split('.').map(|n| n.trim().parse().ok());
    Some([n.next()??, n.next()??, n.next()??])
}

fn var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute())
}
fn list(dir: PathBuf) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path())
}
fn named(p: &Path, start: &str) -> bool {
    p.file_name().is_some_and(|n| n.to_string_lossy().starts_with(start))
}
/// Where programs for the terminal are, those of npm too.
fn commands() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path).filter(|d| d.is_absolute()).collect();
    dirs.extend(var("USERPROFILE").map(|h| h.join(r".local\bin")));
    dirs.extend(var("APPDATA").map(|d| d.join("npm")));
    dirs
}
/// The folders of an extension for VS Code, and for whatever is made from that.
fn extensions(start: &str) -> Vec<PathBuf> {
    let editors = var("USERPROFILE").into_iter().flat_map(list).filter(|p| named(p, "."));
    editors.flat_map(|e| list(e.join("extensions"))).filter(|p| named(p, start)).collect()
}
fn claude_places() -> Vec<PathBuf> {
    // npm puts a script on the path. The program it starts lies next to it.
    let mut all: Vec<PathBuf> = commands().iter().flat_map(|d| [d.join("claude.exe"), d.join(r"node_modules\@anthropic-ai\claude-code\bin\claude.exe")]).collect();
    all.extend(extensions("anthropic.claude-code-").iter().map(|p| p.join(r"resources\native-binary\claude.exe")));
    // The Claude app brings one of its own, in a folder for its version and there perhaps in one more.
    let editions = var("LOCALAPPDATA").into_iter().flat_map(|l| {
        let packages = list(l.join("Packages")).filter(|p| named(p, "Claude_")).map(|p| p.join(r"LocalCache\Roaming\Claude"));
        list(l.join("Claude-Data")).chain(packages).collect::<Vec<_>>()
    });
    for version in editions.chain(var("APPDATA").map(|d| d.join("Claude"))).flat_map(|d| list(d.join("claude-code"))) {
        all.extend(list(version.clone()).map(|d| d.join("claude.exe")));
        all.push(version.join("claude.exe"));
    }
    all.retain(|p| p.is_file());
    all
}
/// The Codex that was installed last. Its file does not say which version it is.
fn find_codex() -> Option<PathBuf> {
    let mut all: Vec<PathBuf> = commands().iter().map(|d| d.join("codex.exe")).filter(|p| p.is_file()).collect();
    // npm and the extensions keep one for each kind of processor, some folders down.
    for root in commands().iter().map(|d| d.join(r"node_modules\@openai")).chain(extensions("openai.chatgpt-").iter().map(|p| p.join("bin"))) {
        below(root, 8, &mut all);
    }
    all.into_iter().filter_map(|p| Some((p.metadata().ok()?.modified().ok()?, p))).max().map(|x| x.1)
}
fn find_antigravity() -> Option<PathBuf> {
    let mut dirs = Vec::new();
    dirs.extend(var("LOCALAPPDATA").map(|l| l.join(r"agy\bin")));
    dirs.extend(commands());
    dirs.extend(var("LOCALAPPDATA").map(|l| l.join(r"Programs\Antigravity\bin")));
    dirs.extend(var("USERPROFILE").map(|h| h.join(r".gemini\antigravity\bin")));
    for name in ["agy.exe", "agy.cmd"] {
        if let Some(found) = dirs.iter().map(|d| d.join(name)).find(|p| p.is_file()) {
            return Some(found);
        }
    }
    None
}
fn below(dir: PathBuf, deep: u32, found: &mut Vec<PathBuf>) {
    for p in list(dir) {
        if p.is_dir() {
            if deep > 0 {
                below(p, deep - 1, found);
            }
        } else if p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("codex.exe")) {
            found.push(p);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// PowerShell alone can take half a minute to start on a busy machine.
    const LONG: Duration = Duration::from_secs(180);

    #[test]
    fn asks_only_when_it_is_worth_it() {
        let due = |at, outcome, seen, by| Memory { at, outcome, plans: Vec::new(), in_flight: false }.due(5000, seen, by, false);
        assert!(due(None, Outcome::None, None, Audience::Bar) && due(None, Outcome::None, Some(4000), Audience::Panel));
        assert!(!due(None, Outcome::None, None, Audience::Nobody), "nobody sees it");
        assert!(!due(None, Outcome::None, Some(4500), Audience::Panel), "somebody else has just told");
        // A failure waits as long as an answer does (except transient Silent, which retries after RETRY_WAIT).
        for o in [Outcome::Limits, Outcome::Missing, Outcome::Nothing] {
            assert!(!due(Some(4500), o, None, Audience::Panel) && due(Some(4400), o, None, Audience::Panel), "{o:?}");
        }
        assert!(!due(Some(4980), Outcome::Silent, None, Audience::Panel) && due(Some(4960), Outcome::Silent, None, Audience::Panel));
        assert!(due(Some(3200), Outcome::Limits, None, Audience::Bar) && !due(Some(3201), Outcome::Limits, None, Audience::Bar), "every half hour on the bar");
        assert!(due(Some(9000), Outcome::Limits, Some(9000), Audience::Panel), "the clock was set back");
        assert!(!due(Some(0), Outcome::Spent, None, Audience::Panel), "never again");
        // Force bypasses cooldown, but never in_flight or Spent.
        let busy = Memory { at: Some(4999), outcome: Outcome::Limits, plans: Vec::new(), in_flight: true };
        assert!(!busy.due(5000, None, Audience::Panel, true));
        let fresh = Memory { at: Some(4999), outcome: Outcome::Limits, plans: Vec::new(), in_flight: false };
        assert!(fresh.due(5000, None, Audience::Panel, true));
        // Passed reset triggers immediate refresh (but resets_at == 0 does NOT).
        let w_zero = usage::Window { used: 0.0, resets_at: 0, length: 18000, ..Default::default() };
        let no_reset = Memory { at: Some(4900), outcome: Outcome::Limits, plans: vec![Plan { windows: vec![w_zero], ..Default::default() }], in_flight: false };
        assert!(!no_reset.due(5000, None, Audience::Panel, false));
        let w_passed = usage::Window { used: 50.0, resets_at: 4990, length: 18000, ..Default::default() };
        let passed = Memory { at: Some(4900), outcome: Outcome::Limits, plans: vec![Plan { windows: vec![w_passed], ..Default::default() }], in_flight: false };
        assert!(passed.due(5000, None, Audience::Panel, false));
    }
    #[test]
    fn preserves_cached_plans_on_transient_failure() {
        let mut m = Memory::NEW;
        let p = Plan { id: "antigravity:gemini-models".into(), maker: "Antigravity".into(), ..Default::default() };
        m.heard(Ok(Report::Plans(vec![p.clone()])));
        assert_eq!((m.outcome, m.plans.len()), (Outcome::Limits, 1));
        m.heard(Err(Outcome::Silent));
        assert_eq!((m.outcome, m.plans.as_slice()), (Outcome::Silent, std::slice::from_ref(&p)));
    }
    #[test]
    fn talks_with_antigravity_cli() {
        let json =
            r#"{"status":"SUCCESS","command":{"name":"usage","data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.75,"reset_time":"2026-12-31T10:00:00Z"}]}]}}}"#;
        let (exe, dir) = fake("agy", &format!("echo {json}"));
        let Ok(Report::Plans(plans)) = antigravity(&exe, &dir, LONG) else { panic!("no antigravity plans") };
        assert_eq!(plans.len(), 1);
        assert_eq!((plans[0].id.as_str(), plans[0].windows[0].used), ("antigravity:gemini-models", 25.0));
        let _ = std::fs::remove_dir_all(dir);
        let (exe, dir) = fake("agy-empty", "echo {}");
        assert_eq!(antigravity(&exe, &dir, LONG), Ok(Report::Nothing));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn takes_the_newest_program_that_knows_the_question() {
        let of = |all: &[&str]| newest(all.iter().map(PathBuf::from).collect(), |p| version(p.to_str()?));
        assert_eq!(of(&["2.1.99", "2.1.358.0", "2.1.217"]), Ok("2.1.358.0".into()));
        assert_eq!((of(&["2.1.168", "1.9.999"]), of(&["2.1.169"])), (Err(Outcome::Old), Ok("2.1.169".into())));
        assert_eq!((of(&[]), of(&["", "2.1", "2.x.400"])), (Err(Outcome::Missing), Err(Outcome::Missing)));
    }
    /// A program that does this, in a folder of its own.
    fn fake(name: &str, script: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("smooth-ask-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("fake.cmd");
        std::fs::write(&exe, format!("@echo off\r\n{script}\r\n")).unwrap();
        (exe, dir)
    }
    #[test]
    fn never_asks_again_once_it_cost_something() {
        for (name, says, outcome, times) in [
            ("spent", r#"{"type":"result","num_turns":1,"total_cost_usd":0.01}"#, Outcome::Spent, 1),
            ("free", r#"{"usage_report":{"rate_limits":{"limits":[{"group":"session","percent":7}]}}}"#, Outcome::Limits, 3),
        ] {
            let (exe, dir) = fake(name, &format!("echo %*>>\"%~dp0asked.txt\"\r\necho {says}"));
            let mut m = Memory::NEW;
            for now in [10_000, 20_000, 30_000] {
                if m.due(now, None, Audience::Panel, false) {
                    m.at = Some(now);
                    m.heard(claude(&exe, &dir, LONG));
                }
            }
            let asked = std::fs::read_to_string(dir.join("asked.txt")).unwrap();
            assert!(asked.lines().all(|l| l.trim() == "-p /usage --output-format stream-json --verbose --safe-mode --no-session-persistence --tools \"\""), "{asked}");
            assert_eq!((m.outcome, asked.lines().count()), (outcome, times));
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    #[test]
    fn talks_with_codex() {
        // Batch files lose a line that comes together with another one.
        let script = r#"$in = [Console]::In
$a = $in.ReadLine()
'{"method":"news"}'
'{"id":1,"result":{}}'
$b = $in.ReadLine() + $in.ReadLine()
Set-Content "$PSScriptRoot\a.txt" $a
Set-Content "$PSScriptRoot\b.txt" $b
'{"id":2,"result":{"rateLimits":{"limitId":"codex","primary":{"usedPercent":19,"resetsAt":700}}}}'
Start-Sleep 300"#;
        let (exe, dir) = fake("codex", "powershell -NoProfile -ExecutionPolicy Bypass -File \"%~dp0fake.ps1\"");
        std::fs::write(dir.join("fake.ps1"), script).unwrap();
        let Ok(Report::Limits(p)) = codex(&exe, &dir, LONG) else { panic!("no limits") };
        assert_eq!((p.id.as_str(), p.windows[0].used), ("codex", 19.0));
        let said = |f: &str| std::fs::read_to_string(dir.join(f)).unwrap();
        assert!(said("a.txt").contains(r#""method":"initialize""#));
        assert_eq!(said("b.txt").trim(), r#"{"method":"initialized"}{"id":2,"method":"account/rateLimits/read"}"#);
        let _ = std::fs::remove_dir_all(dir);
        // One that is not signed in, and one that hangs.
        let (exe, dir) = fake("codex-no", "set /p a=\r\necho {\"id\":1,\"error\":{\"message\":\"no\"}}");
        assert_eq!(codex(&exe, &dir, LONG), Ok(Report::Nothing));
        let _ = std::fs::remove_dir_all(dir);
        let (exe, dir) = fake("codex-hangs", "ping -n 300 127.0.0.1 >nul");
        assert_eq!(codex(&exe, &dir, Duration::from_secs(2)), Err(Outcome::Silent));
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn finds_codex_some_folders_down() {
        let (_, dir) = fake("below", "");
        let deep = dir.join(r"codex\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\codex");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("codex.exe"), "x").unwrap();
        let mut found = vec![];
        below(dir.clone(), 8, &mut found);
        assert_eq!(found, [deep.join("codex.exe")]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
