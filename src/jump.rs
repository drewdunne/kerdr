//! Jumping in: Kerdr steps aside and runs herdr full screen on the card's workspace, then takes
//! the screen back when you leave. herdr runs as Kerdr's child, attached locally or with
//! `herdr --remote`, so its own detach (prefix+q) is the way back.

use std::io::stdout;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self as crossterm_event, DisableBracketedPaste, DisableFocusChange, DisableMouseCapture,
    EnableBracketedPaste, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};

use crate::config::Machine;
use crate::herdr;
use crate::herdr_keys::{self, Request};
use crate::transport::{self, HERDR_VARS, Target};

pub struct Jump {
    pub machine: Machine,
    pub session: String,
    pub workspace: String,
    /// The tab in that workspace to land on, when the card's work runs in one tab of it.
    pub tab: Option<String>,
    /// Only that tab will do: when it has closed, the jump stops (`Outcome::TabGone`) rather
    /// than land on whichever tab the workspace shows, which may be other work's.
    pub strict: bool,
    pub label: String,
    /// How many other cards need you, for the hint shown inside herdr.
    pub others: usize,
    pub via: Via,
    /// herdr's prefix as you type it (`ctrl+b` unless your config says otherwise).
    pub prefix: String,
    /// Whether Kerdr's two keys are in that machine's herdr config.
    pub keys: bool,
}

/// While herdr or SSH has the terminal, Ctrl+C belongs to them: Kerdr shares their process group,
/// so it catches the signal and does nothing. (Ignoring it outright would pass that on to them.)
struct CtrlCToHerdr {
    #[cfg(unix)]
    previous: libc::sighandler_t,
}

#[cfg(unix)]
extern "C" fn nothing(_: libc::c_int) {}

impl CtrlCToHerdr {
    fn new() -> CtrlCToHerdr {
        #[cfg(unix)]
        {
            let handler = nothing as extern "C" fn(libc::c_int) as libc::sighandler_t;
            // SAFETY: installs a handler that does nothing; it touches no state.
            let previous = unsafe { libc::signal(libc::SIGINT, handler) };
            CtrlCToHerdr { previous }
        }
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(windows_ctrl_c), 1);
        }
        #[cfg(not(unix))]
        CtrlCToHerdr {}
    }
}

#[cfg(windows)]
unsafe extern "system" fn windows_ctrl_c(event: u32) -> i32 {
    i32::from(
        event == windows_sys::Win32::System::Console::CTRL_C_EVENT
            || event == windows_sys::Win32::System::Console::CTRL_BREAK_EVENT,
    )
}

impl Drop for CtrlCToHerdr {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(windows_ctrl_c), 0);
        }
        #[cfg(unix)]
        // SAFETY: puts back the handler that was there before.
        unsafe {
            libc::signal(libc::SIGINT, self.previous);
        }
    }
}

/// The terminal's line settings as they were before herdr's window opened. herdr puts them back
/// when it exits cleanly, but one stopped by a signal, or cut off, can leave the terminal raw:
/// Enter then sends a bare carriage return, so the pause after it could never end, and the board
/// would save that raw state as its own to restore on quit (intent 0411).
struct TtyModes {
    #[cfg(unix)]
    saved: Option<libc::termios>,
}

impl TtyModes {
    fn capture() -> TtyModes {
        #[cfg(unix)]
        {
            // SAFETY: tcgetattr only fills the struct it's given; zeroed is a valid termios.
            let mut t: libc::termios = unsafe { std::mem::zeroed() };
            let ok = unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut t) } == 0;
            TtyModes {
                saved: ok.then_some(t),
            }
        }
        #[cfg(not(unix))]
        TtyModes {}
    }

    fn restore(&self) {
        #[cfg(unix)]
        if let Some(t) = &self.saved {
            // SAFETY: sets back settings tcgetattr read from the same terminal.
            unsafe {
                libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, t);
            }
        }
    }
}

/// How herdr's window reaches a session on another machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Via {
    /// This machine's own session.
    Local,
    /// `herdr --remote`: herdr draws here and the session runs there.
    Remote,
    /// herdr runs there and is drawn over SSH. Used when that session's herdr is older than this
    /// machine's and speaks another protocol: `herdr --remote` would then stop to ask whether to
    /// restart the other machine's server, which stops every agent in it. A window drawn this way
    /// can't take a pasted image (herdr's `remote_image_paste` works only in `herdr --remote`).
    Ssh,
}

/// Picks how to attach: `herdr --remote` when the session's server speaks the same protocol as
/// this machine's herdr, or is the same herdr or newer; plain SSH otherwise. An older server on the
/// same protocol is attached without herdr asking anything (herdr 0.9.5 to 0.9.1, both protocol
/// 22), and only `herdr --remote` carries a pasted image across (intent 0939).
pub fn choose_via(
    machine: &Machine,
    server: Option<&str>,
    here: Option<&str>,
    same_protocol: bool,
) -> Via {
    if machine.is_local() {
        return Via::Local;
    }
    if same_protocol {
        return Via::Remote;
    }
    let (Some(server), Some(here)) = (
        server.and_then(herdr::parse_version),
        here.and_then(herdr::parse_version),
    ) else {
        return Via::Ssh;
    };
    if server < here { Via::Ssh } else { Via::Remote }
}

/// Whether a session can be reached by a held connection: another machine, whose herdr is the very
/// same version as this one's. Anything else goes through `herdr --remote` or SSH, which handle a
/// difference between them.
pub fn same_herdr(machine: &Machine, server: Option<&str>, here: Option<&str>) -> bool {
    choose_via(machine, server, here, false) == Via::Remote
        && server.and_then(herdr::parse_version) == here.and_then(herdr::parse_version)
}

/// The herdr config a window run over SSH uses there: that machine's own, with the sidebar
/// hidden. Written into its cache, so Kerdr needs nothing installed there.
const REMOTE_CLIENT_CONFIG: &str = r#"C="${HERDR_CONFIG_PATH:-$HOME/.config/herdr/config.toml}"
D="${XDG_CACHE_HOME:-$HOME/.cache}/kerdr"
mkdir -p "$D"
if [ -f "$C" ]; then src="$C"; else src=/dev/null; fi
awk 'BEGIN { done = 0 }
  /^[ \t]*sidebar_(start_collapsed|collapsed_mode)[ \t]*=/ { next }
  { print }
  /^\[ui\][ \t]*$/ && !done { print "sidebar_start_collapsed = true"; print "sidebar_collapsed_mode = \"hidden\""; done = 1 }
  END { if (!done) { print ""; print "[ui]"; print "sidebar_start_collapsed = true"; print "sidebar_collapsed_mode = \"hidden\"" } }' "$src" > "$D/herdr-client.toml"
"#;

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Board,
    Next,
    /// herdr says the workspace isn't there: it closed after the board last read it.
    Closed,
    /// herdr says the tab a strict jump was for isn't there; nothing was opened.
    TabGone,
    /// herdr says the session's server isn't running: it stopped since the board last read it,
    /// so the workspace is gone with it, as `Closed`, but for a reason worth saying.
    Stopped,
    Failed(String),
    /// herdr there, or the connection to its machine, didn't answer however many times Kerdr
    /// asked (intent 0591, K3-12, K3-13): the board waits for it to answer again and goes in then.
    /// The words say why, as "herdr on build-box didn't answer in 12 s, three times in a row".
    Unanswered(String),
}

pub fn target(machine: &Machine) -> Target {
    match &machine.ssh {
        Some(host) => Target::Ssh(host.clone()),
        None => Target::Local,
    }
}

fn herdr_args(session: &str, rest: &[&str]) -> Vec<String> {
    let mut v = vec!["--session".to_string(), session.to_string()];
    v.extend(rest.iter().map(|s| s.to_string()));
    v
}

fn first_line(out: &transport::Output) -> String {
    out.stderr
        .lines()
        .chain(out.stdout.lines())
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no answer")
        .to_string()
}

/// herdr's own refusal, from the JSON it prints on a failed command (`{"error":{"code","message"}}`,
/// on stderr since 0.9.1): its code and its message.
fn herdr_error(out: &transport::Output) -> Option<(String, String)> {
    out.stderr
        .lines()
        .chain(out.stdout.lines())
        .filter_map(|line| line.find('{').map(|i| &line[i..]))
        .filter_map(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .find_map(|v| {
            let error = v.get("error")?;
            Some((
                error["code"].as_str().unwrap_or_default().to_string(),
                error["message"].as_str().unwrap_or_default().to_string(),
            ))
        })
}

/// Why herdr refused, in its own words: its error's message rather than the JSON around it.
fn why(out: &transport::Output) -> String {
    match herdr_error(out) {
        Some((_, message)) if !message.trim().is_empty() => message.trim().to_string(),
        _ => first_line(out),
    }
}

/// Why the board didn't go in when herdr on a machine didn't answer a focus in time, after
/// `tries` tries (intent 0591).
pub fn no_answer(machine: &str, tries: usize) -> String {
    match tries {
        0 | 1 => format!("herdr on {machine} didn't answer in 12 s"),
        n => format!(
            "herdr on {machine} didn't answer in 12 s, {} times in a row, so it's very slow or stuck there",
            match n {
                2 => "two".to_string(),
                3 => "three".into(),
                n => n.to_string(),
            }
        ),
    }
}

/// What the board says while it asks herdr, or its machine, again (intent 0591, K3-12, K3-13).
fn still_waiting(machine: &str, unreachable: Option<&str>) -> String {
    match unreachable {
        Some(detail) => {
            format!("{machine} didn't answer ({detail}); trying again… Esc stops waiting.")
        }
        None => format!("Still waiting on herdr on {machine}… Esc stops waiting."),
    }
}

/// What the board says when SSH stopped a focus for something only Andrew can answer: as the
/// machine's own banner says it, with where to answer it (intent 0591, K3-13).
fn ssh_needs_you(machine: &str, problem: &transport::Problem) -> String {
    let detail = problem.detail().trim_end_matches('.');
    match problem {
        transport::Problem::HostKey(_) => format!(
            "SSH wants a decision about {machine}'s host key: {detail}. On the machines screen (M), ⏎ on it answers it."
        ),
        _ => format!(
            "SSH wants a password or another key for {machine}: {detail}. On the machines screen (M), ⏎ on it lets you type it."
        ),
    }
}

/// Reads the keys pressed meanwhile, dropping them all so none reaches an agent or starts a second
/// jump: whether Esc was one of them (intent 0591, K3-12).
pub fn esc_pressed() -> bool {
    use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind};
    let mut esc = false;
    while crossterm_event::poll(Duration::ZERO).unwrap_or(false) {
        if let Ok(Event::Key(k)) = crossterm_event::read()
            && k.code == KeyCode::Esc
            && k.kind != KeyEventKind::Release
        {
            esc = true;
        }
    }
    esc
}

/// Something to say on the board once a jump is over (intent 0591): `take_note` gets it.
static NOTE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

/// What the last jump left to say on the board.
pub fn take_note() -> Option<String> {
    NOTE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// How many times more a focus herdr didn't answer in time is asked (about 36 s in all), and one
/// herdr refused (intent 0591): herdr may be slow, or reloading.
const FOCUS_TIMEOUTS_AGAIN: usize = 2;
const FOCUS_REFUSALS_AGAIN: usize = 1;
const FOCUS_PAUSE: Duration = Duration::from_secs(1);
/// The pauses before each new try of a focus whose connection to its machine failed: about 20 s
/// in all with the tries themselves (intent 0591, K3-13).
const FOCUS_BACKOFF: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

/// The workspace herdr says a tab it focused is in, from `tab focus`'s answer.
fn tab_workspace(text: &str) -> Option<String> {
    let start = text.find('{')?;
    let v: serde_json::Value = serde_json::from_str(&text[start..]).ok()?;
    v.pointer("/result/tab/workspace_id")?
        .as_str()
        .map(str::to_string)
}

/// Focuses the card's workspace, then its tab when it names one; `run` runs one herdr command.
/// None when herdr is ready to attach. Unless herdr answers that it focused the tab in the card's
/// workspace, the workspace is focused again: a tab that has closed leaves it on its own without
/// an error, and a tab herdr finds in another workspace, or an answer lost on the way, may have
/// taken herdr to another workspace. Before each new try, `wait` shows why on the board and says
/// whether Andrew pressed Esc meanwhile, which stops it (`Outcome::Board`).
fn focus(
    t: &Target,
    jump: &Jump,
    mut run: impl FnMut(&[String]) -> transport::Output,
    pause: &dyn Fn(Duration),
    wait: &mut dyn FnMut(&str) -> bool,
) -> Option<Outcome> {
    let workspace = herdr_args(&jump.session, &["workspace", "focus", &jump.workspace]);
    let machine = jump.machine.name.as_str();
    // Asked again by itself before anything is said: herdr slow under load, or reloading, or a
    // connection that dropped for a moment (intent 0591). What it says for sure (the workspace or
    // its session gone, SSH wanting Andrew) is taken at once. Still no answer after that, the
    // board waits for one and goes in then (K3-12, K3-13).
    let (mut timeouts, mut refusals, mut drops) = (0, 0, 0);
    loop {
        let out = run(&workspace);
        let problem = transport::classify(t, &out);
        // SSH needs Andrew (a host key, a password): never tried again, nor answered for him.
        if let Some(p) = problem.as_ref().filter(|p| p.needs_you()) {
            return Some(Outcome::Failed(ssh_needs_you(machine, p)));
        }
        let refused = focus_refused(t, jump, &out, timeouts + 1);
        let passing = matches!(refused, Some(Outcome::Failed(_)));
        if passing && out.timed_out {
            if timeouts >= FOCUS_TIMEOUTS_AGAIN {
                return Some(Outcome::Unanswered(no_answer(machine, timeouts + 1)));
            }
            timeouts += 1;
            if wait(&still_waiting(machine, None)) {
                return Some(Outcome::Board);
            }
            continue;
        }
        // Its connection failed on the way (reset, refused, no route): asked again with longer
        // pauses, then the board waits for the machine to answer (K3-13).
        if let (true, Some(transport::Problem::Unreachable(detail))) = (passing, &problem) {
            let Some(gap) = FOCUS_BACKOFF.get(drops) else {
                return Some(Outcome::Unanswered(format!(
                    "Couldn't reach {machine}: {detail}"
                )));
            };
            drops += 1;
            if wait(&still_waiting(machine, Some(detail))) {
                return Some(Outcome::Board);
            }
            pause(*gap);
            continue;
        }
        if passing && refusals < FOCUS_REFUSALS_AGAIN {
            refusals += 1;
            pause(FOCUS_PAUSE);
            continue;
        }
        if refused.is_some() {
            return refused;
        }
        break;
    }
    if let Some(tab) = &jump.tab {
        let focus_tab = herdr_args(&jump.session, &["tab", "focus", tab]);
        let mut out = run(&focus_tab);
        // Refused for something other than the tab being gone: herdr may be reloading, so it's
        // asked once more before anything is said (intent 0591).
        if jump.strict
            && !out.ok()
            && !out.timed_out
            && transport::classify(t, &out).is_none()
            && !tab_gone(&out)
            && !session_stopped(&out)
        {
            pause(FOCUS_PAUSE);
            out = run(&focus_tab);
        }
        // herdr focused it, in another workspace: it's still the card's own tab, moved. Kerdr
        // goes there rather than call that a refusal (intent 0591).
        if jump.strict && out.ok() && tab_workspace(&out.stdout).is_some() {
            return None;
        }
        let in_place = out.ok() && tab_workspace(&out.stdout).is_some_and(|w| w == jump.workspace);
        if jump.strict && !in_place {
            // Only that tab will do: anything short of herdr saying it focused it, in the card's
            // workspace, stops the jump. Herdr is put back on the workspace in case the tab took
            // it elsewhere, but nothing is opened.
            let _ = run(&workspace);
            if out.timed_out {
                return Some(Outcome::Unanswered(no_answer(machine, 1)));
            }
            if let Some(problem) = transport::classify(t, &out) {
                if problem.needs_you() {
                    return Some(Outcome::Failed(ssh_needs_you(machine, &problem)));
                }
                return Some(Outcome::Unanswered(format!(
                    "Couldn't reach {machine}: {}",
                    problem.detail()
                )));
            }
            if tab_gone(&out) {
                return Some(Outcome::TabGone);
            }
            if session_stopped(&out) {
                return Some(Outcome::Stopped);
            }
            return Some(Outcome::Failed(format!(
                "herdr couldn't open {}'s tab: {}",
                jump.label,
                why(&out)
            )));
        }
        if !in_place {
            return focus_refused(t, jump, &run(&workspace), 1);
        }
    }
    None
}

/// Why herdr's answer to focusing the card's workspace stops the jump, if it does; `tries` is how
/// many times it has been asked.
fn focus_refused(
    t: &Target,
    jump: &Jump,
    out: &transport::Output,
    tries: usize,
) -> Option<Outcome> {
    if out.timed_out {
        return Some(Outcome::Failed(format!(
            "{}; ⏎ tries again.",
            no_answer(&jump.machine.name, tries)
        )));
    }
    if let Some(problem) = transport::classify(t, out) {
        return Some(Outcome::Failed(format!(
            "Couldn't reach {}: {}",
            jump.machine.name,
            problem.detail()
        )));
    }
    if !out.ok() {
        if workspace_gone(out) {
            return Some(Outcome::Closed);
        }
        if session_stopped(out) {
            return Some(Outcome::Stopped);
        }
        return Some(Outcome::Failed(format!(
            "herdr couldn't open {}: {}",
            jump.label,
            why(out)
        )));
    }
    None
}

/// Whether herdr refused because the tab no longer exists.
fn tab_gone(out: &transport::Output) -> bool {
    !out.ok()
        && [&out.stdout, &out.stderr]
            .iter()
            .any(|s| s.contains("\"tab_not_found\""))
}

/// Whether herdr refused because the workspace no longer exists.
fn workspace_gone(out: &transport::Output) -> bool {
    herdr_error(out).is_some_and(|(code, _)| code == "workspace_not_found")
        || [&out.stdout, &out.stderr]
            .iter()
            .any(|s| s.contains("\"workspace_not_found\""))
}

/// Whether herdr refused because the session's server isn't running: it stopped (a restart, an
/// update, a crash) since the board last read it, and every workspace in it with it.
fn session_stopped(out: &transport::Output) -> bool {
    !out.ok()
        && (herdr_error(out).is_some_and(|(code, _)| code == "server_not_running")
            || [&out.stdout, &out.stderr]
                .iter()
                .any(|s| s.contains("\"server_not_running\"")))
}

pub struct TerminalFlags {
    pub keyboard: bool,
}

/// What the board says while it gets herdr ready on a card: herdr's own calls come first, and can
/// take seconds over a slow connection (intent 0411).
pub fn opening(label: &str, machine: &str, local: bool) -> String {
    if local {
        format!("Opening {label}…")
    } else {
        format!("Opening {label} on {machine}…")
    }
}

/// Throws away keys pressed while the board was waiting on herdr, so they never reach an agent's
/// prompt once herdr is attached, nor jump again once back on the board.
fn drop_pending_keys() {
    while crossterm_event::poll(Duration::ZERO).unwrap_or(false) {
        let _ = crossterm_event::read();
    }
}

pub fn leave(flags: &TerminalFlags) {
    let mut out = stdout();
    if flags.keyboard {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    let _ = execute!(
        out,
        DisableMouseCapture,
        DisableBracketedPaste,
        LeaveAlternateScreen,
        ratatui::crossterm::cursor::Show
    );
    let _ = disable_raw_mode();
}

pub fn enter(terminal: &mut DefaultTerminal, flags: &TerminalFlags) {
    let _ = enable_raw_mode();
    let mut out = stdout();
    #[cfg(windows)]
    {
        use std::io::Write;
        // A forcibly closed Herdr client cannot undo the host's Windows input protocol or
        // modifyOtherKeys mode itself. Return the host to the board's ordinary key path.
        let _ = out.write_all(b"\x1b[?9001l\x1b[>4;0m\x1b[?7h");
    }
    // herdr resets these when it exits, but not when its window is cut off over SSH. The
    // board takes pastes whole (the new-intent box keeps their line breaks).
    let _ = execute!(
        out,
        DisableMouseCapture,
        DisableFocusChange,
        EnableBracketedPaste,
        EnterAlternateScreen,
        ratatui::crossterm::cursor::Hide
    );
    if flags.keyboard {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    if flags.keyboard {
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let _ = terminal.clear();
    drop_pending_keys();
}

/// How herdr's window reaches a session through a connection Kerdr holds: this machine's herdr
/// client, connected to the session's forwarded socket, as `herdr --remote` runs it behind its own
/// bridge.
fn held_client(host: &str, session: &str, socket: &Path) -> Command {
    let mut c = Command::new("herdr");
    c.arg("client")
        .env("HERDR_CLIENT_SOCKET_PATH", socket)
        .env("HERDR_REMOTE_KEYBINDINGS", "server")
        .env(
            "HERDR_REATTACH_COMMAND",
            format!("herdr --remote {host} --session {session}"),
        );
    c
}

/// A window that closed with an error this soon never really opened: a held connection that had
/// just gone, say. Going in the usual way is what to try before saying anything.
const FAILED_AT_ONCE: Duration = Duration::from_secs(3);

/// How a herdr window ended.
struct Attached {
    status: Option<std::process::ExitStatus>,
    request: Option<Request>,
    took: Duration,
}

impl Attached {
    fn failed_at_once(&self) -> bool {
        self.request.is_none()
            && self.took < FAILED_AT_ONCE
            && self.status.is_some_and(|s| !s.success())
    }
}

/// How often a herdr window's watcher looks for Kerdr's keys. Pressing one shows nothing until
/// it's seen, so this is most of how long the key feels; each look is one short herdr call
/// (intent 0491). Windows has no shared ssh connection, so there each look at another machine is a
/// whole new sign-in: that keeps the slower pace it always had.
fn look_every(signs_in_each_time: bool) -> Duration {
    Duration::from_millis(if signs_in_each_time { 700 } else { 200 })
}

/// Kerdr's keys acted on lately, kept from one herdr window to the next: a token is cleared on a
/// thread nothing waits for, so later windows can open while it's still there, and he can have
/// hopped through several cards by then (intent 0491).
static RECENT_KEYS: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

/// How long a key stays in `RECENT_KEYS`. Longer than a clearing can take (6 s) plus the second
/// before a window opened that still counts as fresh, after which a leftover token is old news.
const KEY_REMEMBERED: Duration = Duration::from_secs(10);

/// One herdr call in a session, for a window's watcher and the threads it starts.
fn on_herdr(
    t: &Target,
    herdr_bin: &str,
    session: &str,
    rest: &[&str],
    secs: u64,
) -> transport::Output {
    let args = herdr_args(session, rest);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    transport::run_herdr(t, herdr_bin, &refs, Duration::from_secs(secs))
}

/// What one herdr window's watcher knows between looks.
struct KeyWatch {
    /// The machine and session it watches: a workspace's id and a token's value mean nothing
    /// without them.
    place: String,
    /// When the window opened, in seconds.
    started: u64,
    /// Tokens this window has seen, and sent to be cleared, so a slow connection doesn't get one
    /// call for each look and one whose clearing failed never counts as a new key here.
    clearing: Vec<String>,
}

impl KeyWatch {
    fn new(place: String, started: u64) -> KeyWatch {
        KeyWatch {
            place,
            started,
            clearing: Vec::new(),
        }
    }

    /// One look at the session's workspaces: the key pressed, if any, and the workspaces whose
    /// tokens to clear. A token counts once: its key must be new, or one uncleared token would jump
    /// a second time, since a window takes a token from up to a second before it opened. A key
    /// pressed on another workspace in the same second as the last one is a new key.
    fn look(
        &mut self,
        list: &[herdr::Workspace],
        recent: &Mutex<Vec<(String, Instant)>>,
    ) -> (Option<Request>, Vec<String>) {
        let mut heard = None;
        let mut to_clear = Vec::new();
        let mut recent = recent.lock().unwrap_or_else(|e| e.into_inner());
        recent.retain(|(_, at)| at.elapsed() < KEY_REMEMBERED);
        for w in list {
            let Some(value) = w.tokens.get(herdr_keys::TOKEN) else {
                continue;
            };
            let name = format!("{}/{}/{value}", self.place, w.workspace_id);
            let new_here = !self.clearing.contains(&name);
            if new_here {
                self.clearing.push(name.clone());
                to_clear.push(w.workspace_id.clone());
            }
            // A key pressed before this visit began is old news.
            let fresh = value
                .split(':')
                .nth(1)
                .and_then(|s| s.trim().parse::<u64>().ok())
                .is_none_or(|at| at + 1 >= self.started);
            if heard.is_none() && fresh && new_here && !recent.iter().any(|(n, _)| *n == name) {
                heard = herdr_keys::parse_request(value);
                if heard.is_some() {
                    recent.push((name, Instant::now()));
                }
            }
        }
        (heard, to_clear)
    }
}

/// While you're in herdr: every this often, `tick` lets the board keep up.
const TICK_EVERY: Duration = Duration::from_secs(1);

/// Runs one herdr window until it closes, watching for Kerdr's keys.
fn attach(
    cmd: &mut Command,
    t: &Target,
    jump: &Jump,
    tick: &mut dyn FnMut(),
) -> std::io::Result<Attached> {
    let begun = Instant::now();
    let started = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut child = cmd.spawn()?;

    // Watch for Kerdr's keys: a kerdr_jump token on any of the session's workspaces.
    let stop = Arc::new(AtomicBool::new(false));
    let request: Arc<Mutex<Option<Request>>> = Arc::new(Mutex::new(None));
    {
        let (stop, request) = (stop.clone(), request.clone());
        let (t, herdr_bin, session) = (t.clone(), jump.machine.herdr.clone(), jump.session.clone());
        let body = if jump.keys && jump.others > 0 {
            format!(
                "{p} q: back to the board · {p} space: next that needs you ({n} more)",
                p = jump.prefix,
                n = jump.others
            )
        } else {
            format!("{} q: back to the board", jump.prefix)
        };
        // What Kerdr says on arrival goes on a thread of its own: herdr's window takes a moment to
        // come up, and looking for a key mustn't wait for that or for its answer (intent 0491).
        {
            let (stop, t, herdr_bin, session) =
                (stop.clone(), t.clone(), herdr_bin.clone(), session.clone());
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(600));
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let rest = [
                    "notification",
                    "show",
                    "kerdr",
                    "--body",
                    &body,
                    "--position",
                    "top-right",
                ];
                on_herdr(&t, &herdr_bin, &session, &rest, 6);
            });
        }
        let place = format!("{}/{session}", jump.machine.name);
        let look_gap = look_every(cfg!(windows) && jump.machine.ssh.is_some());
        thread::spawn(move || {
            let mut watch = KeyWatch::new(place, started);
            while !stop.load(Ordering::Relaxed) {
                let out = on_herdr(&t, &herdr_bin, &session, &["workspace", "list"], 6);
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(list) = herdr::parse_workspace_list(&out.stdout) {
                    let (heard, to_clear) = watch.look(&list, &RECENT_KEYS);
                    // The request first: only it takes the window down, and clearing the token
                    // can take a slow connection seconds. Nothing waits for the clearing, which is
                    // why `RECENT_KEYS` is kept.
                    if let Some(r) = heard {
                        *request.lock().unwrap() = Some(r);
                    }
                    for wid in to_clear {
                        let (t, herdr_bin, session) =
                            (t.clone(), herdr_bin.clone(), session.clone());
                        thread::spawn(move || {
                            let rest = [
                                "workspace",
                                "report-metadata",
                                wid.as_str(),
                                "--source",
                                "kerdr",
                                "--clear-token",
                                herdr_keys::TOKEN,
                            ];
                            on_herdr(&t, &herdr_bin, &session, &rest, 6);
                        });
                    }
                    if heard.is_some() {
                        break;
                    }
                }
                thread::sleep(look_gap);
            }
        });
    }
    let mut asked_to_close = false;
    let mut ticked = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if !asked_to_close && request.lock().unwrap().is_some() {
                    close_client(&mut child);
                    asked_to_close = true;
                }
                if ticked.elapsed() >= TICK_EVERY {
                    tick();
                    ticked = Instant::now();
                }
                thread::sleep(Duration::from_millis(30));
            }
            Err(_) => break None,
        }
    };
    stop.store(true, Ordering::Relaxed);
    let request = *request.lock().unwrap();
    Ok(Attached {
        status,
        request,
        took: begun.elapsed(),
    })
}

/// What a jump asks of the board while it runs.
pub trait Meanwhile {
    /// Now and then while herdr's window is open: the board keeps up, unseen.
    fn tick(&mut self);
    /// Between tries while herdr, or its machine, doesn't answer: `line` shows on the board.
    /// Whether Andrew pressed Esc meanwhile, to stop waiting (intent 0591, K3-12).
    fn waiting(&mut self, terminal: &mut DefaultTerminal, line: &str) -> bool;
}

/// Goes into herdr on the card's workspace. `held` is the socket of a connection Kerdr holds for
/// this session, when it has one; `meanwhile` keeps the board up to date while you're in there,
/// and says why while herdr is asked again. `opened` says whether a window really opened,
/// whatever way it ended.
#[allow(clippy::too_many_arguments)]
pub fn run(
    terminal: &mut DefaultTerminal,
    flags: &TerminalFlags,
    jump: &Jump,
    client_config: &Path,
    held: Option<&crate::hold::HeldWay>,
    meanwhile: &mut dyn Meanwhile,
    opened: &mut bool,
) -> Outcome {
    let t = target(&jump.machine);
    let herdr_bin = jump.machine.herdr.clone();

    // A newly attached herdr window opens on the session's focused workspace, on its active tab.
    let focused = focus(
        &t,
        jump,
        |args| {
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            transport::run_herdr(&t, &herdr_bin, &refs, Duration::from_secs(12))
        },
        &std::thread::sleep,
        &mut |line| meanwhile.waiting(terminal, line),
    );
    if let Some(outcome) = focused {
        // Esc while it waited: back on the board, saying so.
        if outcome == Outcome::Board {
            *NOTE.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!(
                "Stopped waiting for herdr on {}.",
                jump.machine.name
            ));
        }
        // Keys pressed while herdr didn't answer (another ⏎) mustn't start a second try before
        // the reason is read.
        drop_pending_keys();
        return outcome;
    }

    let mut cmd = client_command(&t, jump, jump.via, &herdr_bin, client_config);

    // A held connection first, if its machine answers through it; when that window never really
    // opens, the usual way.
    let held = held.filter(|h| h.answers(crate::hold::ANSWER_WITHIN));
    let mut through_held = match (&jump.machine.ssh, jump.via, held) {
        (Some(host), Via::Remote, Some(way)) => {
            let mut c = held_client(host, &jump.session, &way.socket);
            for var in HERDR_VARS {
                c.env_remove(var);
            }
            if !client_config.as_os_str().is_empty() {
                c.env("HERDR_CONFIG_PATH", client_config);
            }
            c.env("KERDR", "1");
            Some(c)
        }
        _ => None,
    };
    let ctrl_c = CtrlCToHerdr::new();
    drop_pending_keys();
    leave(flags);
    let tty = TtyModes::capture();
    #[cfg(windows)]
    let console_modes = crate::windows::ConsoleModes::capture();
    let mut tick = || meanwhile.tick();
    let first = through_held
        .as_mut()
        .and_then(|c| attach(c, &t, jump, &mut tick).ok())
        .filter(|a| !a.failed_at_once());
    tty.restore();
    let attached = match first {
        Some(a) => a,
        None => {
            if through_held.is_some() {
                // A client stopped short may have left its modes on, which aren't line settings.
                leave(flags);
                let _ = execute!(stdout(), DisableFocusChange);
            }
            match attach(&mut cmd, &t, jump, &mut tick) {
                Ok(a) => a,
                Err(e) => {
                    // This machine's herdr can't be started: another machine's session goes the
                    // other way in, its own herdr drawn over SSH, the same machine and session
                    // (intent 0591, K3-17).
                    let again = other_way_in(&jump.machine, jump.via, &e).map(|via| {
                        let mut c = client_command(&t, jump, via, &herdr_bin, client_config);
                        (via, attach(&mut c, &t, jump, &mut tick))
                    });
                    match again {
                        Some((_, Ok(a))) => a,
                        again => {
                            let (via, e) = match again {
                                Some((via, Err(e))) => (via, e),
                                _ => (jump.via, e),
                            };
                            #[cfg(windows)]
                            drop(console_modes);
                            enter(terminal, flags);
                            return Outcome::Failed(couldnt_start(
                                &jump.machine,
                                via,
                                &herdr_bin,
                                &e,
                            ));
                        }
                    }
                }
            }
        }
    };
    #[cfg(windows)]
    drop(console_modes);
    tty.restore();
    *opened = !attached.failed_at_once();
    let (status, result) = (attached.status, attached.request);
    // herdr's own words on why its window closed (SSH failing, an update under way, versions
    // that don't match) are on the plain screen: they stay there until you've read them, since
    // the board would cover them (intent 0411).
    let outcome = finish_client(
        status.map(|s| s.code()),
        result,
        &jump.machine.name,
        |text| {
            use std::io::Write;
            println!("\n{text}");
            let _ = stdout().flush();
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
        },
    );
    enter(terminal, flags);
    drop(ctrl_c);
    outcome
}

/// herdr's window for `jump` the way `via` names: herdr here, `herdr --remote`, or that machine's
/// own herdr over SSH (its settings prepared there first), with herdr's variables left out.
fn client_command(
    t: &Target,
    jump: &Jump,
    via: Via,
    herdr_bin: &str,
    client_config: &Path,
) -> Command {
    let session_args: Vec<&str> = if jump.session == "default" {
        vec![]
    } else {
        vec!["--session", &jump.session]
    };
    let mut cmd = match (&jump.machine.ssh, via) {
        (Some(host), Via::Ssh) => {
            let mut out = transport::run_script(t, REMOTE_CLIENT_CONFIG, Duration::from_secs(12));
            if !out.ok() {
                std::thread::sleep(FOCUS_PAUSE);
                out = transport::run_script(t, REMOTE_CLIENT_CONFIG, Duration::from_secs(12));
            }
            // Only a cosmetic setting failed: the card opens with herdr's own settings, and the
            // board says so after (intent 0591).
            let own_settings = !out.ok();
            if own_settings {
                *NOTE.lock().unwrap_or_else(|e| e.into_inner()) = Some(format!(
                    "herdr's window on {} opened with its own settings, so its sidebar shows: Kerdr couldn't prepare its usual ones ({}).",
                    jump.machine.name,
                    first_line(&out)
                ));
            }
            let config = if own_settings {
                String::new()
            } else {
                "HERDR_CONFIG_PATH=\"${XDG_CACHE_HOME:-$HOME/.cache}/kerdr/herdr-client.toml\" "
                    .to_string()
            };
            ssh_client(host, herdr_bin, &session_args, &config)
        }
        (Some(host), _) => {
            let mut c = Command::new("herdr");
            c.args(["--remote", host, "--remote-keybindings", "server"]);
            c.args(&session_args);
            c
        }
        (None, _) => {
            let mut c = Command::new(expand_home(herdr_bin));
            c.args(&session_args);
            c
        }
    };
    for var in HERDR_VARS {
        cmd.env_remove(var);
    }
    if !client_config.as_os_str().is_empty() {
        cmd.env("HERDR_CONFIG_PATH", client_config);
    }
    cmd.env("KERDR", "1");
    cmd
}

/// That machine's own herdr, drawn here over `ssh -t`, on `host`'s session: `config` sets its
/// window's settings there, or is empty for herdr's own.
fn ssh_client(host: &str, herdr_bin: &str, session_args: &[&str], config: &str) -> Command {
    let words: Vec<String> = session_args.iter().map(|a| transport::quote(a)).collect();
    let script = format!(
        "{}; unset {}; {config}KERDR=1 exec {} {}",
        transport::PATH_PREFIX,
        HERDR_VARS.join(" "),
        transport::herdr_word(herdr_bin),
        words.join(" ")
    );
    let mut c = Command::new("ssh");
    c.args(transport::ssh_args().iter().filter(|a| *a != "-T"))
        .arg("-t")
        .arg("--")
        .arg(host)
        .arg(format!("sh -c {}", transport::quote(&script)));
    c
}

/// The other way into another machine's session when this machine's herdr couldn't be started
/// for `herdr --remote` (not installed, not on the path, not allowed): that machine's own herdr
/// over SSH, which reaches the same machine and the same session (intent 0591, K3-17). Never a
/// herdr here in its place. None for this machine's own sessions, and for a window already going
/// over SSH: `herdr --remote` there could ask to restart the other machine's older server, which
/// stops every agent in it.
fn other_way_in(machine: &Machine, via: Via, error: &std::io::Error) -> Option<Via> {
    use std::io::ErrorKind;
    let missing = matches!(
        error.kind(),
        ErrorKind::NotFound | ErrorKind::PermissionDenied
    );
    (machine.ssh.is_some() && via == Via::Remote && missing).then_some(Via::Ssh)
}

/// What the board says when herdr's window couldn't be started at all, in the words of what was
/// missing (intent 0591, K3-17): this machine's herdr, or ssh to reach another.
fn couldnt_start(machine: &Machine, via: Via, herdr_bin: &str, error: &std::io::Error) -> String {
    use std::io::ErrorKind;
    let missing = error.kind() == ErrorKind::NotFound;
    match (&machine.ssh, via) {
        (None, _) if missing => {
            let path = expand_home(herdr_bin);
            if path.contains('/') || path.contains('\\') {
                format!("herdr isn't installed here (looked for {path}).")
            } else {
                format!("herdr isn't installed here (looked for {path} on this machine's PATH).")
            }
        }
        (Some(_), Via::Ssh) if missing => format!(
            "Couldn't reach {}: ssh isn't installed here, and herdr's window on another machine needs it.",
            machine.name
        ),
        (Some(_), Via::Ssh) => format!("Couldn't start ssh to reach {}: {error}", machine.name),
        (Some(_), _) => format!("Couldn't start herdr to reach {}: {error}", machine.name),
        (None, _) => format!("Couldn't start herdr: {error}"),
    }
}

/// What a herdr window's end means. `exit` is None when its status couldn't be read, and
/// Some(None) when a signal stopped it. A clean exit is herdr's own detach, however soon it
/// came. When it failed, `pause` is given what to say on the plain screen, under herdr's own
/// words, before the board comes back.
fn finish_client(
    exit: Option<Option<i32>>,
    request: Option<Request>,
    machine: &str,
    pause: impl FnOnce(&str),
) -> Outcome {
    let outcome = outcome_of(exit, request, machine);
    if let Outcome::Failed(_) = outcome {
        let how = match exit {
            Some(Some(c)) => format!("with exit code {c}"),
            Some(None) => "when a signal stopped it".to_string(),
            None => "and Kerdr couldn't read why".to_string(),
        };
        pause(&format!(
            "herdr's window on {machine} closed {how}. What it said is above. Press Enter to go back to Kerdr."
        ));
    }
    outcome
}

fn outcome_of(exit: Option<Option<i32>>, request: Option<Request>, machine: &str) -> Outcome {
    match (request, exit) {
        (Some(Request::Next), _) => Outcome::Next,
        (Some(Request::Board), _) => Outcome::Board,
        (None, Some(Some(0))) => Outcome::Board,
        (None, Some(Some(c))) => Outcome::Failed(format!(
            "herdr's window on {machine} closed with exit code {c}; its own message is on the screen you just saw. The board is as it was."
        )),
        (None, Some(None)) => Outcome::Failed(format!(
            "herdr's window on {machine} was stopped from outside Kerdr; the agents in it are untouched, and ⏎ opens it again."
        )),
        (None, None) => Outcome::Failed(format!(
            "Kerdr lost track of herdr's window on {machine} (the system didn't say how it ended); the agents in it are untouched, and ⏎ opens it again."
        )),
    }
}

/// Close only the attached client. Never terminate a tree or a server when stepping out.
pub fn close_client(child: &mut std::process::Child) {
    #[cfg(unix)]
    // SAFETY: child is our live, unreaped client. SIGTERM lets Herdr restore the terminal.
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    #[cfg(windows)]
    {
        let _ = child.kill();
    }
}

/// Hands the whole terminal to something that needs it (your editor, for a backlog item's text)
/// as a jump hands it to herdr, runs `f`, and takes it back; the board redraws after. Ctrl+C
/// belongs to it meanwhile, and the terminal's own settings are put back however it ended.
pub fn hand_over<T>(
    terminal: &mut DefaultTerminal,
    flags: &TerminalFlags,
    f: impl FnOnce() -> T,
) -> T {
    let ctrl_c = CtrlCToHerdr::new();
    drop_pending_keys();
    leave(flags);
    let tty = TtyModes::capture();
    #[cfg(windows)]
    let console_modes = crate::windows::ConsoleModes::capture();
    let out = f();
    #[cfg(windows)]
    drop(console_modes);
    tty.restore();
    enter(terminal, flags);
    drop(ctrl_c);
    out
}

/// Runs a command in the foreground on the plain terminal, for things that need you: answering
/// SSH, or herdr's own setup. Returns whether it exited cleanly.
pub fn foreground(
    terminal: &mut DefaultTerminal,
    flags: &TerminalFlags,
    intro: &str,
    cmd: &mut Command,
) -> bool {
    let _ctrl_c = CtrlCToHerdr::new();
    leave(flags);
    #[cfg(windows)]
    let console_modes = crate::windows::ConsoleModes::capture();
    println!("\n{intro}\n");
    for var in HERDR_VARS {
        cmd.env_remove(var);
    }
    let status = cmd.status();
    let ok = status.as_ref().is_ok_and(|s| s.success());
    #[cfg(windows)]
    drop(console_modes);
    if !ok {
        println!(
            "\n{} Press Enter to go back to Kerdr.",
            not_finished(cmd, &status)
        );
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
    }
    enter(terminal, flags);
    ok
}

/// Which command didn't finish, and how, for the plain screen before Enter (intent 0591).
fn not_finished(cmd: &Command, status: &std::io::Result<std::process::ExitStatus>) -> String {
    let program = cmd.get_program().to_string_lossy();
    match status {
        Ok(s) => match s.code() {
            Some(code) => format!("{program} ended with exit code {code}, so that didn't finish."),
            None => format!("{program} was stopped by a signal, so that didn't finish."),
        },
        Err(e) => format!("{program} couldn't be run ({e})."),
    }
}

pub fn expand_home(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => format!("{}/{rest}", crate::config::home().display()),
        None => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(ssh: Option<&str>) -> Machine {
        Machine {
            name: "m".into(),
            ssh: ssh.map(Into::into),
            herdr: "herdr".into(),
            feed: None,
            hidden: false,
        }
    }

    fn with_key(id: &str, value: &str) -> herdr::Workspace {
        herdr::Workspace {
            workspace_id: id.into(),
            tokens: [(herdr_keys::TOKEN.to_string(), value.to_string())].into(),
            ..Default::default()
        }
    }

    #[test]
    fn a_key_jumps_once_though_its_token_is_still_there_when_the_next_window_opens() {
        // Its token is cleared on a thread nothing waits for, and a window takes a token from up
        // to a second before it opened (intent 0491).
        let last = Mutex::new(Vec::new());
        let mut first = KeyWatch::new("m/web".into(), 100);
        let token = [with_key("w1", "next:100")];
        assert_eq!(
            first.look(&token, &last),
            (Some(Request::Next), vec!["w1".to_string()])
        );
        let mut next = KeyWatch::new("m/web".into(), 101);
        let (heard, clear) = next.look(&token, &last);
        assert_eq!(heard, None, "the same key, still there");
        assert_eq!(
            clear,
            ["w1"],
            "asked again, in case the first clearing failed"
        );
        // Asked once a window: looks come five times a second, whatever a connection is doing.
        assert_eq!(next.look(&token, &last), (None, vec![]));
        // A key pressed on the card it went on to is a new key, even in the same second.
        assert_eq!(
            next.look(
                &[with_key("w1", "next:100"), with_key("w2", "next:101")],
                &last
            ),
            (Some(Request::Next), vec!["w2".to_string()])
        );
        let same_second = next.look(&[with_key("w3", "board:101")], &last);
        assert_eq!(same_second, (Some(Request::Board), vec!["w3".to_string()]));
    }

    #[test]
    fn hopping_through_two_cards_never_makes_the_first_key_jump_again() {
        // Next on w1, Next on w2 within a second or two, and w1's clearing still running or failed:
        // the third window never closes on a card he hasn't seen.
        let last = Mutex::new(Vec::new());
        let w1 = with_key("w1", "next:100");
        let w2 = with_key("w2", "next:101");
        let mut first = KeyWatch::new("m/web".into(), 100);
        assert_eq!(
            first.look(std::slice::from_ref(&w1), &last).0,
            Some(Request::Next)
        );
        let mut second = KeyWatch::new("m/web".into(), 101);
        assert_eq!(
            second.look(&[w1.clone(), w2.clone()], &last).0,
            Some(Request::Next)
        );
        let mut third = KeyWatch::new("m/web".into(), 101);
        assert_eq!(third.look(&[w1, w2], &last).0, None);
    }

    #[test]
    fn a_token_is_forgotten_only_once_it_is_too_old_to_count() {
        let key = with_key("w1", "next:100");
        let name = "m/web/w1/next:100".to_string();
        let Some(long_ago) = Instant::now().checked_sub(KEY_REMEMBERED) else {
            return;
        };
        let last = Mutex::new(vec![(name.clone(), long_ago)]);
        // Nothing keeps a key for ever, however many go by.
        let mut watch = KeyWatch::new("m/web".into(), 200);
        assert_eq!(watch.look(std::slice::from_ref(&key), &last).0, None);
        assert!(last.lock().unwrap().is_empty());
        // A window still open past that never takes a token it has already seen for a new key.
        let mut watch = KeyWatch::new("m/web".into(), 100);
        last.lock().unwrap().push((name, long_ago));
        assert_eq!(
            watch.look(std::slice::from_ref(&key), &last).0,
            Some(Request::Next)
        );
        last.lock().unwrap().clear();
        assert_eq!(watch.look(std::slice::from_ref(&key), &last).0, None);
    }

    #[test]
    fn a_look_on_windows_at_another_machine_keeps_the_slower_pace() {
        // A whole ssh sign-in for each look there, with no shared connection (intent 0491).
        assert_eq!(look_every(true), Duration::from_millis(700));
        assert_eq!(look_every(false), Duration::from_millis(200));
    }

    #[test]
    fn a_key_from_before_the_window_opened_is_cleared_and_ignored() {
        let last = Mutex::new(Vec::new());
        let mut watch = KeyWatch::new("m/web".into(), 100);
        assert_eq!(
            watch.look(&[with_key("w1", "next:98")], &last),
            (None, vec!["w1".to_string()])
        );
        // What it can't read is cleared and ignored too.
        assert_eq!(
            watch.look(&[with_key("w2", "dance")], &last),
            (None, vec!["w2".to_string()])
        );
        assert!(last.lock().unwrap().is_empty());
        // The second before it opened still counts: the two clocks may differ a little.
        assert_eq!(
            watch.look(&[with_key("w3", "board:99")], &last).0,
            Some(Request::Board)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_key_closes_the_window_at_once_whatever_herdr_is_slow_at() {
        // Neither what Kerdr says on arrival nor clearing the token holds up seeing the key, or
        // closing the window (intent 0491). A stand-in herdr and a stand-in window.
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let bin = dir.path().join("herdr");
        std::fs::write(
            &bin,
            format!(
                r#"#!/bin/sh
case "$*" in
  *"notification show"*) echo said >>"{log}"; exec sleep 5;;
  *"workspace list"*) echo '{{"id":"cli","result":{{"type":"workspace_list","workspaces":[{{"workspace_id":"w-keyed","tokens":{{"kerdr_jump":"next:{now}"}}}}]}}}}';;
  *"report-metadata w-keyed"*) echo clearing >>"{log}"; sleep 5; echo cleared >>"{log}";;
esac
"#,
                log = log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut watched = jump(None);
        watched.machine.herdr = bin.display().to_string();
        let mut window = Command::new("sleep");
        window.arg("60");
        let t = std::time::Instant::now();
        let attached = attach(&mut window, &Target::Local, &watched, &mut || {}).unwrap();
        assert_eq!(attached.request, Some(Request::Next));
        assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
        let by = std::time::Instant::now() + Duration::from_secs(4);
        let said = || std::fs::read_to_string(&log).unwrap_or_default();
        while !said().contains("clearing") && std::time::Instant::now() < by {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(said().contains("clearing"), "{}", said());
        assert!(!said().contains("cleared"), "{}", said());
    }

    #[test]
    fn a_held_connection_needs_the_same_herdr_at_both_ends_on_another_machine() {
        let remote = machine(Some("server"));
        assert!(same_herdr(&remote, Some("0.9.1"), Some("0.9.1")));
        assert!(!same_herdr(&remote, Some("0.9.1"), Some("0.9.3")));
        assert!(!same_herdr(&remote, Some("0.9.3"), Some("0.9.1")));
        assert!(!same_herdr(&remote, None, Some("0.9.1")));
        assert!(!same_herdr(&machine(None), Some("0.9.1"), Some("0.9.1")));
    }

    #[test]
    fn a_held_window_is_herdrs_client_on_the_forwarded_socket() {
        let c = held_client("server", "ARK", Path::new("/run/h1-2.sock"));
        assert_eq!(c.get_program(), "herdr");
        assert_eq!(c.get_args().collect::<Vec<_>>(), ["client"]);
        let envs: Vec<_> = c
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_str().unwrap().to_string(),
                    v.unwrap().to_str().unwrap().to_string(),
                )
            })
            .collect();
        assert!(envs.contains(&("HERDR_CLIENT_SOCKET_PATH".into(), "/run/h1-2.sock".into())));
        assert!(envs.contains(&("HERDR_REMOTE_KEYBINDINGS".into(), "server".into())));
        assert!(envs.contains(&(
            "HERDR_REATTACH_COMMAND".into(),
            "herdr --remote server --session ARK".into()
        )));
    }

    #[cfg(unix)]
    #[test]
    fn only_a_quick_failure_goes_in_the_usual_way_instead() {
        use std::os::unix::process::ExitStatusExt;
        let failed = std::process::ExitStatus::from_raw(1 << 8);
        let clean = std::process::ExitStatus::from_raw(0);
        let ended = |status, request, secs| Attached {
            status: Some(status),
            request,
            took: Duration::from_secs(secs),
        };
        assert!(ended(failed, None, 0).failed_at_once());
        assert!(!ended(clean, None, 0).failed_at_once(), "prefix q");
        assert!(!ended(failed, None, 3).failed_at_once(), "it was open");
        assert!(!ended(failed, Some(Request::Board), 0).failed_at_once());
    }

    #[test]
    fn opening_names_the_machine_only_when_its_not_this_one() {
        assert_eq!(
            opening("0411", "LAB-Server", false),
            "Opening 0411 on LAB-Server…"
        );
        assert_eq!(opening("0411", "AMD-LZM4", true), "Opening 0411…");
    }

    #[test]
    fn older_servers_are_reached_over_plain_ssh() {
        let remote = machine(Some("server"));
        assert_eq!(
            choose_via(&remote, Some("0.9.1"), Some("0.9.3"), false),
            Via::Ssh
        );
        assert_eq!(
            choose_via(&remote, Some("0.9.5"), Some("0.9.5"), false),
            Via::Remote
        );
        assert_eq!(
            choose_via(&remote, Some("0.9.5"), Some("0.9.3"), false),
            Via::Remote
        );
        assert_eq!(choose_via(&remote, None, Some("0.9.3"), false), Via::Ssh);
        assert_eq!(
            choose_via(&machine(None), Some("0.9.1"), Some("0.9.3"), false),
            Via::Local
        );
    }

    #[test]
    fn older_servers_on_the_same_protocol_are_reached_with_herdr_remote() {
        // herdr --remote is what carries a pasted image; plain SSH can't (intent 0939).
        let remote = machine(Some("server"));
        assert_eq!(
            choose_via(&remote, Some("0.9.1"), Some("0.9.5"), true),
            Via::Remote
        );
        assert_eq!(
            choose_via(&machine(None), Some("0.9.1"), Some("0.9.5"), true),
            Via::Local
        );
    }

    #[test]
    fn a_closed_workspace_is_told_apart_from_other_failures() {
        // What herdr 0.9.1 prints for `workspace focus` on a workspace that has closed.
        let gone = transport::Output {
            status: Some(1),
            stdout: r#"{"error":{"code":"workspace_not_found","message":"workspace w1 not found"},"id":"cli:workspace:focus"}"#.into(),
            ..Default::default()
        };
        assert!(workspace_gone(&gone));
        let other = transport::Output {
            status: Some(1),
            stderr: "error: couldn't connect to the herdr server".into(),
            ..Default::default()
        };
        assert!(!workspace_gone(&other));
    }

    fn jump(tab: Option<&str>) -> Jump {
        Jump {
            machine: machine(None),
            session: "web".into(),
            workspace: "w4".into(),
            tab: tab.map(Into::into),
            strict: false,
            label: "41-checkout".into(),
            others: 0,
            via: Via::Local,
            prefix: "ctrl+b".into(),
            keys: false,
        }
    }

    /// Runs `focus` against a stand-in herdr that answers each command with `answer`, and returns
    /// the outcome and the commands it was given.
    fn focus_with(
        jump: &Jump,
        answer: impl FnMut(&str) -> transport::Output,
    ) -> (Option<Outcome>, Vec<String>) {
        let (outcome, calls, _) = focus_on(&Target::Local, jump, answer, &mut |_| false);
        (outcome, calls)
    }

    /// As focus_with, on `t`, with `wait` told each line the board shows between tries (it says
    /// whether Esc was pressed): also the pauses between tries.
    fn focus_on(
        t: &Target,
        jump: &Jump,
        mut answer: impl FnMut(&str) -> transport::Output,
        wait: &mut dyn FnMut(&str) -> bool,
    ) -> (Option<Outcome>, Vec<String>, Vec<Duration>) {
        let mut calls = Vec::new();
        let pauses = std::cell::RefCell::new(Vec::new());
        let outcome = focus(
            t,
            jump,
            |args| {
                let line = args.join(" ");
                let out = answer(&line);
                calls.push(line);
                out
            },
            &|d| pauses.borrow_mut().push(d),
            wait,
        );
        (outcome, calls, pauses.into_inner())
    }

    fn says(status: i32, stdout: &str) -> transport::Output {
        transport::Output {
            status: Some(status),
            stdout: stdout.into(),
            ..Default::default()
        }
    }

    // What herdr 0.9.1 prints for each command.
    const WORKSPACE_FOCUSED: &str = r#"{"id":"cli:workspace:focus","result":{"type":"workspace_info","workspace":{"active_tab_id":"w4:t1","focused":true,"workspace_id":"w4"}}}"#;
    const TAB_FOCUSED: &str = r#"{"id":"cli:tab:focus","result":{"tab":{"focused":true,"label":"child","tab_id":"w4:t2","workspace_id":"w4"},"type":"tab_info"}}"#;
    const TAB_GONE: &str = r#"{"error":{"code":"tab_not_found","message":"tab w4:t2 not found"},"id":"cli:tab:focus"}"#;
    const TAB_ELSEWHERE: &str = r#"{"id":"cli:tab:focus","result":{"tab":{"focused":true,"label":"1","tab_id":"w4:t2","workspace_id":"w7"},"type":"tab_info"}}"#;
    const WORKSPACE_GONE: &str = r#"{"error":{"code":"workspace_not_found","message":"workspace w4 not found"},"id":"cli:workspace:focus"}"#;
    const FOCUS_W4: &str = "--session web workspace focus w4";
    const FOCUS_T2: &str = "--session web tab focus w4:t2";

    /// A stand-in herdr that keeps which workspace it has focused: the card's workspace focuses
    /// w4 and answers `restore` once the tab has been tried; the tab moves herdr to `moves_to`
    /// and answers `tab`.
    fn herdr_with(
        moves_to: Option<&'static str>,
        tab: transport::Output,
        restore: transport::Output,
    ) -> (
        impl FnMut(&str) -> transport::Output,
        std::rc::Rc<std::cell::RefCell<&'static str>>,
    ) {
        let focused = std::rc::Rc::new(std::cell::RefCell::new("w1"));
        let state = focused.clone();
        let (mut tab, mut restore) = (Some(tab), Some(restore));
        let mut tried = false;
        let answer = move |c: &str| {
            if c == FOCUS_T2 {
                tried = true;
                if let Some(w) = moves_to {
                    *state.borrow_mut() = w;
                }
                return tab.take().expect("the tab is tried once");
            }
            assert_eq!(c, FOCUS_W4);
            if !tried {
                *state.borrow_mut() = "w4";
                return says(0, WORKSPACE_FOCUSED);
            }
            let out = restore
                .take()
                .expect("the workspace is focused again at most once");
            if out.ok() {
                *state.borrow_mut() = "w4";
            }
            out
        };
        (answer, focused)
    }

    #[test]
    fn a_card_without_a_tab_focuses_only_its_workspace() {
        let (outcome, calls) = focus_with(&jump(None), |_| says(0, WORKSPACE_FOCUSED));
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4]);
    }

    #[test]
    fn a_card_with_a_tab_focuses_it_after_its_workspace() {
        let (answer, focused) = herdr_with(Some("w4"), says(0, TAB_FOCUSED), says(0, ""));
        let (outcome, calls) = focus_with(&jump(Some("w4:t2")), answer);
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2]);
        assert_eq!(*focused.borrow(), "w4");
    }

    #[test]
    fn a_tab_that_has_closed_leaves_the_workspace_without_an_error() {
        let (answer, focused) = herdr_with(None, says(1, TAB_GONE), says(0, WORKSPACE_FOCUSED));
        let (outcome, calls) = focus_with(&jump(Some("w4:t2")), answer);
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2, FOCUS_W4]);
        assert_eq!(*focused.borrow(), "w4");
    }

    #[test]
    fn a_strict_jump_to_a_tab_that_has_closed_stops_instead_of_landing_on_another() {
        let (answer, _) = herdr_with(None, says(1, TAB_GONE), says(0, WORKSPACE_FOCUSED));
        let strict = Jump {
            strict: true,
            ..jump(Some("w4:t2"))
        };
        let (outcome, calls) = focus_with(&strict, answer);
        assert_eq!(outcome, Some(Outcome::TabGone));
        assert_eq!(
            calls,
            [FOCUS_W4, FOCUS_T2, FOCUS_W4],
            "herdr put back, nothing opened"
        );
        // herdr focused it, in another workspace: it's still the card's own tab, moved, so Kerdr
        // goes there and doesn't put herdr back (intent 0591).
        let (answer, focused) = herdr_with(
            Some("w7"),
            says(0, TAB_ELSEWHERE),
            says(0, WORKSPACE_FOCUSED),
        );
        let moved = Jump {
            strict: true,
            ..jump(Some("w4:t2"))
        };
        let (outcome, calls) = focus_with(&moved, answer);
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2]);
        assert_eq!(*focused.borrow(), "w7");
        // Refused once while herdr reloads, then focused: nothing said, and it goes in.
        let mut first = true;
        let (outcome, calls) = focus_with(&moved, |line| {
            if line == FOCUS_W4 {
                says(0, WORKSPACE_FOCUSED)
            } else if std::mem::take(&mut first) {
                says(1, "error: busy")
            } else {
                says(0, TAB_FOCUSED)
            }
        });
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2, FOCUS_T2]);
        // Any other answer short of "focused" stops a strict jump too.
        let (answer_fn, focused) = herdr_with(None, says(0, "garbled"), says(0, WORKSPACE_FOCUSED));
        let outcome = focus_with(&moved, answer_fn).0;
        assert!(matches!(outcome, Some(Outcome::Failed(_))), "{outcome:?}");
        assert_eq!(*focused.borrow(), "w4");
        // Refused twice: said in herdr's own words, and herdr is put back.
        let (outcome, calls) = focus_with(&moved, |line| {
            if line == FOCUS_T2 {
                says(1, "error: busy")
            } else {
                says(0, WORKSPACE_FOCUSED)
            }
        });
        let Some(Outcome::Failed(m)) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(m.contains("error: busy"), "{m}");
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2, FOCUS_T2, FOCUS_W4]);
        // A strict jump to a tab that's there goes in as any other.
        let (answer, _) = herdr_with(Some("w4"), says(0, TAB_FOCUSED), says(0, ""));
        let strict = Jump {
            strict: true,
            ..jump(Some("w4:t2"))
        };
        assert_eq!(focus_with(&strict, answer).0, None);
    }

    #[test]
    fn a_tab_in_another_workspace_goes_back_to_the_cards_workspace() {
        // herdr focuses a tab of another workspace by moving to that workspace.
        let (answer, focused) = herdr_with(
            Some("w7"),
            says(0, TAB_ELSEWHERE),
            says(0, WORKSPACE_FOCUSED),
        );
        let (outcome, calls) = focus_with(&jump(Some("w4:t2")), answer);
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2, FOCUS_W4]);
        assert_eq!(*focused.borrow(), "w4");
    }

    #[test]
    fn a_lost_answer_after_the_tab_moved_herdr_goes_back_to_the_cards_workspace() {
        // The tab focus took effect in another workspace, then its answer never came back.
        let lost = transport::Output {
            timed_out: true,
            ..Default::default()
        };
        let (answer, focused) = herdr_with(Some("w7"), lost, says(0, WORKSPACE_FOCUSED));
        let (outcome, calls) = focus_with(&jump(Some("w4:t2")), answer);
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2, FOCUS_W4]);
        assert_eq!(*focused.borrow(), "w4");
        // An answer that can't be read counts the same.
        let (answer, focused) = herdr_with(Some("w7"), says(0, "garbled"), says(0, ""));
        assert_eq!(focus_with(&jump(Some("w4:t2")), answer).0, None);
        assert_eq!(*focused.borrow(), "w4");
    }

    #[test]
    fn a_workspace_that_cant_be_focused_again_stops_the_jump() {
        let unreachable = transport::Output {
            timed_out: true,
            ..Default::default()
        };
        let (answer, _) = herdr_with(Some("w7"), says(0, TAB_ELSEWHERE), unreachable);
        let (outcome, calls) = focus_with(&jump(Some("w4:t2")), answer);
        assert!(matches!(outcome, Some(Outcome::Failed(_))), "{outcome:?}");
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2, FOCUS_W4]);
        // One that closed meanwhile is reported as closed.
        let (answer, _) = herdr_with(None, says(1, TAB_GONE), says(1, WORKSPACE_GONE));
        assert_eq!(
            focus_with(&jump(Some("w4:t2")), answer).0,
            Some(Outcome::Closed)
        );
    }

    #[test]
    fn a_closed_workspace_is_reported_before_any_tab_is_tried() {
        let (outcome, calls) = focus_with(&jump(Some("w4:t2")), |_| says(1, WORKSPACE_GONE));
        assert_eq!(outcome, Some(Outcome::Closed));
        assert_eq!(calls, [FOCUS_W4]);
    }

    fn says_err(status: i32, stderr: &str) -> transport::Output {
        transport::Output {
            status: Some(status),
            stderr: stderr.into(),
            ..Default::default()
        }
    }

    // What herdr 0.9.1 prints on stderr when the session's server isn't running.
    const NOT_RUNNING: &str = r#"{"id":"cli:workspace:focus","error":{"code":"server_not_running","message":"no herdr server is running at /x/sessions/web/herdr.sock; run `herdr session attach web` to start or attach it"}}"#;

    #[test]
    fn herdr_refusals_on_stderr_are_read_as_on_stdout() {
        let (outcome, calls) = focus_with(&jump(None), |_| says_err(1, WORKSPACE_GONE));
        assert_eq!(outcome, Some(Outcome::Closed));
        assert_eq!(calls, [FOCUS_W4]);
        let (answer, _) = herdr_with(None, says_err(1, TAB_GONE), says(0, WORKSPACE_FOCUSED));
        let strict = Jump {
            strict: true,
            ..jump(Some("w4:t2"))
        };
        assert_eq!(focus_with(&strict, answer).0, Some(Outcome::TabGone));
    }

    #[test]
    fn a_stopped_session_is_told_apart_from_a_failure() {
        let (outcome, calls) = focus_with(&jump(None), |_| says_err(1, NOT_RUNNING));
        assert_eq!(outcome, Some(Outcome::Stopped));
        assert_eq!(calls, [FOCUS_W4]);
    }

    #[test]
    fn an_unknown_herdr_refusal_is_said_in_plain_words() {
        let refusal = r#"{"id":"cli:workspace:focus","error":{"code":"some_new_code","message":"something broke"}}"#;
        let (outcome, _) = focus_with(&jump(None), |_| says_err(1, refusal));
        let Some(Outcome::Failed(m)) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(m.contains("something broke"), "{m}");
        assert!(!m.contains('{') && !m.contains("some_new_code"), "{m}");
        // Words that aren't herdr's JSON are said as they are.
        let (outcome, _) = focus_with(&jump(None), |_| says_err(1, "error: busy"));
        assert_eq!(
            outcome,
            Some(Outcome::Failed(
                "herdr couldn't open 41-checkout: error: busy".into()
            ))
        );
    }

    #[test]
    fn a_focus_that_times_out_says_herdr_didnt_answer_and_waits_for_it() {
        let lost = || transport::Output {
            timed_out: true,
            ..Default::default()
        };
        // Asked three times before anything is said: herdr may be slow under load (intent 0591).
        // Then the board waits for it to answer, rather than leave ⏎ to him (K3-12).
        let (outcome, calls) = focus_with(&jump(None), |_| lost());
        let Some(Outcome::Unanswered(m)) = outcome else {
            panic!("{outcome:?}")
        };
        assert_eq!(calls, [FOCUS_W4, FOCUS_W4, FOCUS_W4]);
        assert!(
            m.contains("didn't answer in 12 s, three times in a row"),
            "{m}"
        );
        assert!(!m.contains("⏎ tries again"), "{m}");
        // Answered the second time: it goes on as if nothing had happened.
        let mut first = true;
        let (outcome, calls) = focus_with(&jump(None), |_| {
            if std::mem::take(&mut first) {
                lost()
            } else {
                says(0, WORKSPACE_FOCUSED)
            }
        });
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4, FOCUS_W4]);
        // Refused once (herdr reloading, say), then focused: the same.
        let mut first = true;
        let (outcome, calls) = focus_with(&jump(None), |_| {
            if std::mem::take(&mut first) {
                says(
                    1,
                    r#"{"error":{"code":"server_reloading","message":"herdr is reloading"}}"#,
                )
            } else {
                says(0, WORKSPACE_FOCUSED)
            }
        });
        assert_eq!(outcome, None);
        assert_eq!(calls, [FOCUS_W4, FOCUS_W4]);
        // Gone is gone: asked once.
        let (outcome, calls) = focus_with(&jump(None), |_| says(1, WORKSPACE_GONE));
        assert_eq!(outcome, Some(Outcome::Closed));
        assert_eq!(calls, [FOCUS_W4]);
        // A strict tab whose focus timed out says the same, with herdr put back.
        let (answer, _) = herdr_with(None, lost(), says(0, WORKSPACE_FOCUSED));
        let strict = Jump {
            strict: true,
            ..jump(Some("w4:t2"))
        };
        let (outcome, calls) = focus_with(&strict, answer);
        let Some(Outcome::Unanswered(m)) = outcome else {
            panic!("{outcome:?}")
        };
        assert!(m.contains("didn't answer in 12 s"), "{m}");
        assert!(!m.contains("no answer"), "{m}");
        assert_eq!(calls, [FOCUS_W4, FOCUS_T2, FOCUS_W4]);
    }

    /// Intent 0591, K3-12: between tries the board says it's still waiting, with Esc to stop; Esc
    /// takes him back to the board at once, asking nothing more.
    #[test]
    fn a_focus_herdr_doesnt_answer_says_it_waits_between_tries_and_esc_stops_it() {
        let lost = || transport::Output {
            timed_out: true,
            ..Default::default()
        };
        let mut lines = Vec::new();
        let (outcome, calls, _) = focus_on(&Target::Local, &jump(None), |_| lost(), &mut |l| {
            lines.push(l.to_string());
            false
        });
        assert!(
            matches!(outcome, Some(Outcome::Unanswered(_))),
            "{outcome:?}"
        );
        assert_eq!(calls.len(), 3);
        assert_eq!(
            lines,
            ["Still waiting on herdr on m… Esc stops waiting."; 2]
        );
        // Esc at the first wait: nothing more is asked.
        let (outcome, calls, _) = focus_on(&Target::Local, &jump(None), |_| lost(), &mut |_| true);
        assert_eq!(outcome, Some(Outcome::Board));
        assert_eq!(calls, [FOCUS_W4]);
    }

    /// Intent 0591, K3-13: a focus whose connection fails on the way is asked again with longer
    /// pauses, about 20 s in all, then the board waits for its machine; SSH wanting Andrew is said
    /// at once, never tried again.
    #[test]
    fn a_focus_whose_connection_fails_is_tried_for_a_while_then_waits_for_its_machine() {
        let t = Target::Ssh("m".into());
        let ssh_said = |stderr: &str| transport::Output {
            status: Some(255),
            stderr: stderr.into(),
            ..Default::default()
        };
        let refused = "ssh: connect to host m port 22: Connection refused";
        let mut lines = Vec::new();
        let (outcome, calls, pauses) = focus_on(&t, &jump(None), |_| ssh_said(refused), &mut |l| {
            lines.push(l.to_string());
            false
        });
        assert_eq!(
            outcome,
            Some(Outcome::Unanswered(format!("Couldn't reach m: {refused}")))
        );
        assert_eq!(calls.len(), 5);
        assert_eq!(pauses, FOCUS_BACKOFF);
        assert_eq!(
            lines[0],
            format!("m didn't answer ({refused}); trying again… Esc stops waiting.")
        );
        // Back on the third try: it goes on as if nothing had happened.
        let mut n = 0;
        let (outcome, calls, _) = focus_on(
            &t,
            &jump(None),
            |_| {
                n += 1;
                if n < 3 {
                    ssh_said(refused)
                } else {
                    says(0, WORKSPACE_FOCUSED)
                }
            },
            &mut |_| false,
        );
        assert_eq!(outcome, None);
        assert_eq!(calls.len(), 3);
        // A host key or a password: said at once, where to answer it, and never tried again.
        for (stderr, words) in [
            (
                "Host key verification failed.",
                "SSH wants a decision about m's host key: Host key verification failed. On the machines screen (M), ⏎ on it answers it.",
            ),
            (
                "m: Permission denied (publickey).",
                "SSH wants a password or another key for m: m: Permission denied (publickey). On the machines screen (M), ⏎ on it lets you type it.",
            ),
        ] {
            let mut waited = false;
            let (outcome, calls, pauses) =
                focus_on(&t, &jump(None), |_| ssh_said(stderr), &mut |_| {
                    waited = true;
                    false
                });
            assert_eq!(outcome, Some(Outcome::Failed(words.into())));
            assert_eq!(calls.len(), 1);
            assert!(pauses.is_empty() && !waited);
        }
    }

    /// Intent 0591, K3-17: when this machine's herdr can't be started for `herdr --remote`,
    /// another machine's session is reached the other way, that machine's own herdr over SSH, on
    /// the same machine and session; never a herdr here in its place.
    #[test]
    fn a_herdr_that_cant_start_here_goes_the_other_way_in_to_the_same_session() {
        use std::io::{Error, ErrorKind};
        let away = machine(Some("build-box"));
        let missing = Error::from(ErrorKind::NotFound);
        assert_eq!(other_way_in(&away, Via::Remote, &missing), Some(Via::Ssh));
        assert_eq!(
            other_way_in(
                &away,
                Via::Remote,
                &Error::from(ErrorKind::PermissionDenied)
            ),
            Some(Via::Ssh)
        );
        // Not for this machine's own session, nor from a window already over SSH (herdr --remote
        // could ask to restart an older server there), nor for another failure.
        assert_eq!(other_way_in(&machine(None), Via::Local, &missing), None);
        assert_eq!(other_way_in(&away, Via::Ssh, &missing), None);
        assert_eq!(
            other_way_in(&away, Via::Remote, &Error::other("busy")),
            None
        );
        // The other way: ssh to that same machine, running its own herdr on the same session.
        let c = ssh_client("build-box", "herdr", &["--session", "web"], "");
        assert_eq!(c.get_program(), "ssh");
        let args: Vec<String> = c
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let at = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[at + 1], "build-box");
        assert!(
            args[at + 2].contains("exec herdr --session web"),
            "{args:?}"
        );
        assert!(args.contains(&"-t".to_string()));
        // What's said when there's no other way: what was missing, and where Kerdr looked.
        assert_eq!(
            couldnt_start(&machine(None), Via::Local, "herdr", &missing),
            "herdr isn't installed here (looked for herdr on this machine's PATH)."
        );
        assert_eq!(
            couldnt_start(&machine(None), Via::Local, "/opt/herdr/herdr", &missing),
            "herdr isn't installed here (looked for /opt/herdr/herdr)."
        );
        assert_eq!(
            couldnt_start(&away, Via::Ssh, "herdr", &missing),
            "Couldn't reach m: ssh isn't installed here, and herdr's window on another machine needs it."
        );
    }

    #[test]
    fn a_herdr_window_that_fails_says_so_and_waits_on_the_plain_screen() {
        let failed = |o: Outcome| match o {
            Outcome::Failed(m) => m,
            other => panic!("{other:?}"),
        };
        let m = failed(outcome_of(Some(Some(1)), None, "LAB-Server"));
        assert!(
            m.contains("exit code 1") && m.contains("its own message"),
            "{m}"
        );
        assert!(m.contains("LAB-Server"), "{m}");
        // herdr's own detach is a clean exit, however soon it comes.
        assert_eq!(outcome_of(Some(Some(0)), None, "m"), Outcome::Board);
        assert_eq!(
            outcome_of(Some(Some(1)), Some(Request::Board), "m"),
            Outcome::Board
        );
        assert_eq!(
            outcome_of(Some(Some(0)), Some(Request::Next), "m"),
            Outcome::Next
        );
        let m = failed(outcome_of(Some(None), None, "m"));
        assert!(m.contains("stopped from outside Kerdr"), "{m}");
        // A failure waits for Enter on the plain screen, where herdr's own words are.
        let mut paused = vec![];
        finish_client(Some(Some(1)), None, "m", |t| paused.push(t.to_string()));
        assert_eq!(paused.len(), 1);
        assert!(paused[0].contains("exit code 1"), "{}", paused[0]);
        assert!(paused[0].contains("Press Enter"), "{}", paused[0]);
        // Leaving herdr as usual doesn't.
        let mut paused = 0;
        let outcome = finish_client(Some(Some(0)), None, "m", |_| paused += 1);
        assert_eq!((outcome, paused), (Outcome::Board, 0));
    }

    #[cfg(unix)]
    #[test]
    fn the_remote_window_config_hides_the_sidebar() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, "[keys]\nprefix = \"ctrl+space\"\n[ui]\nsidebar_start_collapsed = false\naccent = \"x\"\n").unwrap();
        let script = format!(
            "HOME={}\nHERDR_CONFIG_PATH={}\nXDG_CACHE_HOME={}\n{}",
            dir.path().display(),
            cfg.display(),
            dir.path().display(),
            REMOTE_CLIENT_CONFIG
        );
        let out = transport::run_script(&Target::Local, &script, Duration::from_secs(5));
        assert!(out.ok(), "{}", out.stderr);
        let text = std::fs::read_to_string(dir.path().join("kerdr/herdr-client.toml")).unwrap();
        let doc: toml_edit::DocumentMut = text.parse().unwrap();
        assert_eq!(doc["ui"]["sidebar_start_collapsed"].as_bool(), Some(true));
        assert_eq!(doc["ui"]["sidebar_collapsed_mode"].as_str(), Some("hidden"));
        assert_eq!(doc["ui"]["accent"].as_str(), Some("x"));
        assert_eq!(doc["keys"]["prefix"].as_str(), Some("ctrl+space"));
    }
}
