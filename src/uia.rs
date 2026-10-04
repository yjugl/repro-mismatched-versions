//! SR-F1: UI Automation button clicks in Gecko windows, which have no Win32
//! child controls: the downgrade window (`profileDowngrade.xhtml`: `Exit`
//! = the dialog's `accept`, `Create New Profile` = its `extra1`) and the
//! `about:sessionrestore` page of a browser window (`Restore Session` =
//! `errorTryAgain`, `Start New Session` = `errorCancel`, content buttons
//! reached through the window's accessibility tree).
//!
//! `click_button` runs a Windows PowerShell child (like `updater::uia_text`):
//! `AutomationElement.FromHandle(hwnd)`, every descendant of control type
//! Button (retried until the wanted one is there and enabled, or the
//! timeout), then `InvokePattern.Invoke()` on it. The buttons found and the
//! one clicked are recorded (`Click`).
//!
//! SR-O7: the Troubleshoot Mode prompt's `Open` (`+click=Open`, continue in
//! Troubleshoot Mode); its `Refresh Firefox` is refused like Create New Profile.
//!
//! Host guard: `Create New Profile` writes the real
//! `%APPDATA%\Mozilla\Firefox\profiles.ini` (and `installs.ini`), which
//! `--profile` does not redirect, so a click on it is refused unless
//! `BUG1681745_VM=1` (set only by the SR1 VM scripts).

use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The environment variable that allows the `Create New Profile` click.
pub const VM_ENV: &str = "BUG1681745_VM";
/// The downgrade window's button that writes the real `profiles.ini`.
pub const CREATE_NEW_PROFILE: &str = "Create New Profile";
/// SR-O7: the Troubleshoot Mode prompt's buttons (`safeMode.ftl`):
/// `start-troubleshoot-mode` (accept) and `refresh-profile` (extra1).
pub const TROUBLESHOOT_OPEN: &str = "Open";
pub const REFRESH_PROFILE: &str = "Refresh Firefox";
/// Title of the `about:sessionrestore` tab (`restore-page-tab-title`), so
/// the start of the browser window's title while it is selected.
pub const SESSIONRESTORE_TITLE: &str = "Restore Session";
/// How long a click waits for its button to appear (the content of
/// `about:sessionrestore` comes after the window).
pub const CLICK_TIMEOUT: Duration = Duration::from_secs(20);

/// The environment says this is the SR1 VM.
pub fn vm_allowed() -> bool {
    std::env::var(VM_ENV).is_ok_and(|v| v.trim() == "1")
}

/// A requested click: the name given, and the button names it matches
/// (case-insensitive). Aliases: `Quit` / `Exit` / `accept` = the downgrade
/// window's quit button (labelled `Exit` on Windows, `Quit` elsewhere);
/// `extra1` / `create` = `Create New Profile`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClickSpec {
    pub requested: String,
    pub names: Vec<String>,
    /// SR-O16: with an `Open` click (the Troubleshoot Mode prompt), a second
    /// click in the same launch, in the `about:sessionrestore` window that
    /// Troubleshoot Mode opens (`+click=Open+click=Restore Session`).
    pub then: Option<Box<ClickSpec>>,
}

impl ClickSpec {
    /// Refuses an empty name, and `Create New Profile` on the host (module doc).
    pub fn parse(name: &str) -> Result<ClickSpec, String> {
        let requested = name.trim().to_string();
        if requested.is_empty() {
            return Err("empty button name".to_string());
        }
        let names: Vec<String> = match requested.to_ascii_lowercase().as_str() {
            "quit" | "exit" | "accept" => vec!["Exit".to_string(), "Quit".to_string()],
            "extra1" | "create" => vec![CREATE_NEW_PROFILE.to_string()],
            // SR-O7: the Troubleshoot Mode prompt's `accept` (continue in
            // Troubleshoot Mode) and `extra1` (Refresh, refused on the host).
            "open" | "troubleshoot" => vec![TROUBLESHOOT_OPEN.to_string()],
            "refresh" => vec![REFRESH_PROFILE.to_string()],
            _ => vec![requested.clone()],
        };
        let spec = ClickSpec { requested, names, then: None };
        spec.guard()?;
        Ok(spec)
    }

    /// SR-O7: a click for the Troubleshoot Mode prompt (`Open`).
    pub fn is_troubleshoot(&self) -> bool {
        self.names.iter().any(|n| n.eq_ignore_ascii_case(TROUBLESHOOT_OPEN))
    }

    /// The host guard: `Err` for a `Create New Profile` click without `BUG1681745_VM=1`.
    pub fn guard(&self) -> Result<(), String> {
        if self.names.iter().any(|n| n.eq_ignore_ascii_case(REFRESH_PROFILE)) && !vm_allowed() {
            return Err(format!(
                "a '{REFRESH_PROFILE}' click is refused on the host: Refresh (ResetProfile) creates a new profile in the real profiles.ini and moves the data (set {VM_ENV}=1 only in the SR1 VM)"
            ));
        }
        if self.names.iter().any(|n| n.eq_ignore_ascii_case(CREATE_NEW_PROFILE)) && !vm_allowed() {
            return Err(format!(
                "a '{CREATE_NEW_PROFILE}' click is refused on the host: it writes the real \
%APPDATA%\\Mozilla\\Firefox\\profiles.ini / installs.ini, which --profile does not redirect \
(set {VM_ENV}=1 only in the SR1 VM)"
            ));
        }
        match &self.then {
            Some(t) => t.guard(),
            None => Ok(()),
        }
    }

    /// SR-O16: `Open` then `then` (an `about:sessionrestore` button) in one
    /// launch; either order given, `Err` unless exactly one is `Open`.
    pub fn with_then(first: ClickSpec, second: ClickSpec) -> Result<ClickSpec, String> {
        let (mut open, then) = match (first.is_troubleshoot(), second.is_troubleshoot()) {
            (true, false) => (first, second),
            (false, true) => (second, first),
            _ => {
                return Err("two clicks in one launch need exactly one 'Open' (the Troubleshoot Mode prompt) \
and one about:sessionrestore button"
                    .to_string())
            }
        };
        if open.then.is_some() || then.then.is_some() {
            return Err("at most two clicks per launch".to_string());
        }
        open.then = Some(Box::new(then));
        Ok(open)
    }

    /// For file names: `click-<name>` lowercased, other characters as `-`
    /// (SR-O16: `-click-<then>` appended).
    pub fn label(&self) -> String {
        let n: String =
            self.requested.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' }).collect();
        match &self.then {
            Some(t) => format!("click-{n}-{}", t.label()),
            None => format!("click-{n}"),
        }
    }
}

/// What a click did.
#[derive(Clone, Debug, Default)]
pub struct Click {
    /// Which window (`class: title`) and why (`downgrade window` / `about:sessionrestore`).
    pub window: String,
    pub requested: String,
    /// Buttons found under the window (`(disabled)` appended when so), in tree order.
    pub buttons: Vec<String>,
    /// The button invoked (its accessible name).
    pub clicked: Option<String>,
    /// How: `InvokePattern`.
    pub method: Option<String>,
    pub error: Option<String>,
    /// Milliseconds from the launch to the click (after the button search).
    pub at_ms: u64,
    /// The search + invoke took (ms).
    pub took_ms: u64,
    /// After the click: the window's title changed to this, or `(window closed)`,
    /// or unchanged after `AFTER_WAIT`.
    pub after: Option<String>,
    /// The harness closed the window itself (WM_CLOSE) because the click failed
    /// or the window stayed.
    pub fallback_close: bool,
}

/// Buttons listed by `Click::render` (the rest counted).
const RENDER_BUTTONS: usize = 24;

/// After a click, how long to watch the window for a change.
pub const AFTER_WAIT: Duration = Duration::from_secs(5);

impl Click {
    pub fn ok(&self) -> bool {
        self.clicked.is_some() && self.error.is_none()
    }

    pub fn render(&self) -> String {
        let mut s = format!(
            "UI Automation click '{}' in {}: {}\n    buttons found: {}\n",
            self.requested,
            self.window,
            match (&self.clicked, &self.error) {
                (Some(b), None) => format!(
                    "clicked '{b}' ({}) at {} ms (search + invoke {} ms)",
                    self.method.as_deref().unwrap_or("?"),
                    self.at_ms,
                    self.took_ms
                ),
                (Some(b), Some(e)) => format!("'{b}' found, invoke FAILED: {e}"),
                (None, Some(e)) => format!("NOT clicked: {e}"),
                (None, None) => "NOT clicked".to_string(),
            },
            match self.buttons.len() {
                0 => "(none)".to_string(),
                n if n > RENDER_BUTTONS => format!(
                    "{} | ... (+{} more; a browser window also lists its chrome and the preloaded new tab page)",
                    self.buttons[..RENDER_BUTTONS].join(" | "),
                    n - RENDER_BUTTONS
                ),
                _ => self.buttons.join(" | "),
            }
        );
        if let Some(a) = &self.after {
            s.push_str(&format!("    after the click: {a}\n"));
        }
        if self.fallback_close {
            s.push_str("    the harness then closed the window (WM_CLOSE)\n");
        }
        s
    }
}

/// PowerShell single-quoted string literal (PowerShell also takes U+2018,
/// U+2019, U+201A and U+201B as single quotes: doubled too).
fn ps_quote(s: &str) -> String {
    let mut q = String::from("'");
    for c in s.chars() {
        q.push(c);
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            q.push(c);
        }
    }
    q.push('\'');
    q
}

/// Find the button `spec` names under `hwnd` (every UIA descendant of
/// control type Button, retried until it is there and enabled, `timeout`)
/// and invoke it (`InvokePattern`). `window` describes the window for the
/// record; `launch` is the launch start (for `at_ms`). Guarded (module doc).
pub fn click_button(hwnd: usize, window: &str, spec: &ClickSpec, timeout: Duration, launch: Instant) -> Click {
    let mut click = Click { window: window.to_string(), requested: spec.requested.clone(), ..Click::default() };
    if let Err(e) = spec.guard() {
        click.error = Some(e);
        return click;
    }
    let want = spec.names.iter().map(|n| ps_quote(n)).collect::<Vec<_>>().join(",");
    let script = format!(
        "[Console]::OutputEncoding = [Text.Encoding]::UTF8; \
         Add-Type -AssemblyName UIAutomationClient; Add-Type -AssemblyName UIAutomationTypes; \
         $want = @({want}); $t = [char]9; \
         $e = [Windows.Automation.AutomationElement]::FromHandle([IntPtr]{hwnd}); \
         $cond = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Button); \
         $deadline = (Get-Date).AddMilliseconds({ms}); $hit = $null; $all = @(); \
         while ($true) {{ \
           try {{ $all = @($e.FindAll([Windows.Automation.TreeScope]::Descendants, $cond)) }} catch {{ $all = @() }}; \
           $hit = $all | Where-Object {{ $n = $_.Current.Name; $n -and ($want -contains $n.Trim()) -and $_.Current.IsEnabled }} | Select-Object -First 1; \
           if ($hit -or ((Get-Date) -gt $deadline)) {{ break }}; Start-Sleep -Milliseconds 300 \
         }}; \
         foreach ($b in $all) {{ $n = $b.Current.Name; if ($n -and $n.Trim()) {{ $d = ''; if (-not $b.Current.IsEnabled) {{ $d = ' (disabled)' }}; 'BUTTON' + $t + $n.Trim() + $d }} }}; \
         if (-not $hit) {{ 'NOTFOUND'; exit }}; \
         'MATCH' + $t + $hit.Current.Name.Trim(); \
         try {{ $p = $hit.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern); $p.Invoke(); 'CLICKED' + $t + 'InvokePattern' }} \
         catch {{ 'ERROR' + $t + $_.Exception.Message }}",
        ms = timeout.as_millis()
    );
    let start = Instant::now();
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::crash_report::host_env(&mut cmd);
    let child = cmd.spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            click.error = Some(format!("start powershell: {e}"));
            return click;
        }
    };
    let mut out = child.stdout.take();
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(o) = out.as_mut() {
            let _ = std::io::Read::read_to_end(o, &mut buf);
        }
        buf
    });
    let mut err = child.stderr.take();
    let err_reader = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(o) = err.as_mut() {
            let _ = std::io::Read::read_to_end(o, &mut buf);
        }
        buf
    });
    if crate::updater::wait_with_timeout(&mut child, timeout + Duration::from_secs(20)).is_none() {
        let _ = child.kill();
        let _ = child.wait();
        click.error = Some(format!("UI Automation timed out after {} s", (timeout + Duration::from_secs(20)).as_secs()));
        return click;
    }
    click.took_ms = start.elapsed().as_millis() as u64;
    click.at_ms = launch.elapsed().as_millis() as u64;
    let text = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_reader.join().unwrap_or_default()).into_owned();
    let mut found = false;
    for line in text.lines().map(str::trim_end) {
        if let Some(b) = line.strip_prefix("BUTTON\t") {
            click.buttons.push(b.to_string());
        } else if let Some(b) = line.strip_prefix("MATCH\t") {
            click.clicked = Some(b.to_string());
            found = true;
        } else if let Some(m) = line.strip_prefix("CLICKED\t") {
            click.method = Some(m.to_string());
        } else if let Some(e) = line.strip_prefix("ERROR\t") {
            click.error = Some(format!("InvokePattern: {e}"));
        } else if line == "NOTFOUND" {
            click.error = Some(format!(
                "no enabled button named {} within {} s",
                spec.names.iter().map(|n| format!("'{n}'")).collect::<Vec<_>>().join(" / "),
                timeout.as_secs()
            ));
        }
    }
    if !found && click.error.is_none() {
        let e = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output");
        click.error = Some(format!("UI Automation failed: {e}"));
    }
    if found && click.method.is_none() && click.error.is_none() {
        click.error = Some("no result from the invoke".to_string());
    }
    click
}

/// The title of `hwnd`, `None` if it is gone or hidden.
pub fn window_title(hwnd: usize) -> Option<String> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetWindowTextW, IsWindow, IsWindowVisible};
    let h = hwnd as windows_sys::Win32::Foundation::HWND;
    unsafe {
        if IsWindow(h) == 0 || IsWindowVisible(h) == 0 {
            return None;
        }
        let mut buf = [0u16; 512];
        let n = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32);
        Some(String::from_utf16_lossy(&buf[..n.max(0) as usize]))
    }
}

/// After a successful click: watch `hwnd` for `AFTER_WAIT` and describe what
/// changed (`window closed`, `title -> ...`, or unchanged).
pub fn observe_after(hwnd: usize, title_before: &str) -> String {
    let deadline = Instant::now() + AFTER_WAIT;
    loop {
        match window_title(hwnd) {
            None => return "window closed".to_string(),
            Some(t) if t != title_before => return format!("window title -> '{t}'"),
            Some(_) => {}
        }
        if Instant::now() >= deadline {
            return format!("window unchanged after {} s ('{title_before}')", AFTER_WAIT.as_secs());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// `--relaunch-click` (the sweep's `--relaunch-check` and `--relaunch <RUN>`
/// relaunches, with `--relaunch-visible`): set once by `main`.
static RELAUNCH_CLICK: std::sync::OnceLock<ClickSpec> = std::sync::OnceLock::new();

pub fn set_relaunch_click(spec: ClickSpec) {
    let _ = RELAUNCH_CLICK.set(spec);
}

pub fn relaunch_click() -> Option<&'static ClickSpec> {
    RELAUNCH_CLICK.get()
}
