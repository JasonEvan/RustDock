//! Read-only terminal dashboard for the local daemon.

use std::io::{self, Write, stdout};
use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc};
use std::time::{Duration, Instant};

use crossterm::{cursor, event::{self, Event, KeyCode, KeyEventKind, KeyModifiers}, execute, queue, terminal::{self, ClearType}};
use crossterm::style::{Attribute, Color, Print, SetAttribute, SetForegroundColor};
use rustdock_daemon::DashboardRow;
use unicode_width::UnicodeWidthChar;

const REFRESH: Duration = Duration::from_secs(10);

// A guard is created before the first terminal operation, so even a partially
// successful setup is undone. The signal handlers only set a flag; cleanup
// remains on the UI thread.
struct Terminal {
    raw: bool,
    alternate: bool,
    hidden: bool,
    signals: Vec<signal_hook::SigId>,
}

impl Terminal {
    fn enter(stop: Arc<AtomicBool>) -> io::Result<Self> {
        let mut guard = Self { raw: false, alternate: false, hidden: false, signals: Vec::new() };
        for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            guard.signals.push(signal_hook::flag::register(signal, Arc::clone(&stop))?);
        }
        guard.raw = true;
        terminal::enable_raw_mode()?;
        // Mark these before writing: a failed write may still have reached the terminal.
        guard.alternate = true;
        execute!(stdout(), terminal::EnterAlternateScreen)?;
        guard.hidden = true;
        execute!(stdout(), cursor::Hide)?;
        Ok(guard)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if self.hidden { let _ = execute!(stdout(), cursor::Show); }
        if self.alternate { let _ = execute!(stdout(), terminal::LeaveAlternateScreen); }
        if self.raw { let _ = terminal::disable_raw_mode(); }
        for id in self.signals.drain(..) { signal_hook::low_level::unregister(id); }
    }
}

enum View { List, Logs(String) }
enum Reply { List(Result<Vec<DashboardRow>, String>), Logs(Result<Vec<u8>, String>) }

struct App {
    rows: Vec<DashboardRow>,
    selected: Option<String>,
    view: View,
    logs: Vec<String>,
    scroll: usize,
    error: Option<String>,
    loaded: bool,
    generation: u64,
    in_flight: bool,
    pending: bool,
    next_refresh: Instant,
}

impl App {
    fn new() -> Self {
        Self { rows: Vec::new(), selected: None, view: View::List, logs: Vec::new(), scroll: 0,
            error: None, loaded: false, generation: 0, in_flight: false, pending: true,
            next_refresh: Instant::now() }
    }

    fn replace_rows(&mut self, rows: Vec<DashboardRow>) {
        if !self.selected.as_ref().is_some_and(|name| rows.iter().any(|row| &row.name == name)) {
            self.selected = rows.first().map(|row| row.name.clone());
        }
        self.rows = rows;
    }

    fn select(&mut self, delta: isize) {
        if self.rows.is_empty() { return; }
        let index = self.selected.as_ref().and_then(|name| self.rows.iter().position(|row| &row.name == name)).unwrap_or(0);
        let index = index.saturating_add_signed(delta).min(self.rows.len() - 1);
        self.selected = Some(self.rows[index].name.clone());
    }

    fn switch(&mut self, view: View) {
        self.view = view;
        self.generation = self.generation.wrapping_add(1);
        self.error = None;
        self.pending = true;
        self.scroll = 0;
    }

    fn start_request(&mut self, runtime: Option<&Path>, tx: &mpsc::Sender<(u64, Reply)>) {
        if self.in_flight || !self.pending { return; }
        self.pending = false;
        self.in_flight = true;
        let generation = self.generation;
        let runtime: Option<PathBuf> = runtime.map(Path::to_owned);
        let name = match &self.view { View::List => None, View::Logs(name) => Some(name.clone()) };
        let tx = tx.clone();
        std::thread::spawn(move || {
            let reply = match name {
                None => Reply::List(rustdock_daemon::dashboard_snapshot(runtime.as_deref()).map_err(|e| e.to_string())),
                Some(name) => Reply::Logs(rustdock_daemon::dashboard_logs(runtime.as_deref(), &name).map_err(|e| e.to_string())),
            };
            let _ = tx.send((generation, reply));
        });
    }

    fn log_viewport(&self, height: usize) -> usize {
        let notice = self.error.is_some() || self.in_flight || self.pending || self.logs.is_empty();
        height.saturating_sub(3 + usize::from(notice))
    }

    fn scroll_logs(&mut self, delta: isize) -> io::Result<()> {
        let height = usize::from(terminal::size()?.1);
        let max = self.logs.len().saturating_sub(self.log_viewport(height));
        self.scroll = self.scroll.min(max).saturating_add_signed(delta).min(max);
        Ok(())
    }

    fn receive(&mut self, generation: u64, reply: Reply) {
        self.in_flight = false;
        if generation != self.generation { return; }
        match reply {
            Reply::List(Ok(rows)) => { self.replace_rows(rows); self.loaded = true; self.error = None; }
            Reply::Logs(Ok(bytes)) => {
                self.logs = String::from_utf8_lossy(&bytes).lines().map(str::to_owned).collect();
                self.scroll = 0;
                self.error = None;
            }
            Reply::List(Err(error)) | Reply::Logs(Err(error)) => self.error = Some(error),
        }
        if matches!(self.view, View::List) { self.next_refresh = Instant::now() + REFRESH; }
    }
}

// Never send data from the daemon directly to the terminal. In addition to
// C0/C1 controls, remove directional and other invisible formatting controls.
fn safe_char(c: char) -> char {
    if c.is_control() || matches!(c, '\u{00ad}' | '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}') { '�' } else { c }
}

fn clipped(text: &str, width: usize) -> String {
    let mut result = String::new();
    let mut used = 0;
    for c in text.chars().map(safe_char) {
        let n = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + n > width { break; }
        result.push(c);
        used += n;
    }
    result
}

fn cell(text: &str, width: usize) -> String {
    let text = clipped(text, width);
    let used = unicode_width::UnicodeWidthStr::width(text.as_str());
    format!("{text}{:padding$}", "", padding = width.saturating_sub(used))
}

struct Screen<W> {
    out: W,
    width: usize,
    height: usize,
    y: usize,
    color: bool,
}

impl<W: Write> Screen<W> {
    fn line(&mut self, text: &str, attribute: Attribute, color: Color) -> io::Result<()> {
        if self.y >= self.height { return Ok(()); }
        queue!(self.out, cursor::MoveTo(0, self.y as u16), SetAttribute(attribute))?;
        if self.color && color != Color::Reset {
            queue!(self.out, SetForegroundColor(color))?;
        }
        queue!(self.out, Print(clipped(text, self.width)), SetAttribute(Attribute::Reset))?;
        self.y += 1;
        Ok(())
    }

    fn footer(&mut self, keys: &str) -> io::Result<()> {
        if self.height > 2 {
            self.y = self.height - 1;
            self.line(keys, Attribute::Bold, Color::Reset)?;
        }
        Ok(())
    }
}

fn health_color(health: &str) -> Color {
    match health {
        "healthy" => Color::Green,
        "unhealthy" => Color::Red,
        "starting" | "pending" => Color::Yellow,
        _ => Color::Reset,
    }
}

fn render(app: &App, runtime: Option<&Path>, color: bool) -> io::Result<()> {
    let (width, height) = terminal::size()?;
    // Leave the final column unused to avoid auto-wrap and scrolling.
    let mut screen = Screen {
        out: stdout().lock(), width: usize::from(width).saturating_sub(1),
        height: usize::from(height), y: 0, color,
    };
    queue!(screen.out, SetAttribute(Attribute::Reset), terminal::Clear(ClearType::All))?;
    match &app.view {
        View::List => {
            let connection = if app.error.is_some() {
                if app.loaded { "STALE" } else { "OFFLINE" }
            } else if !app.loaded { "CONNECTING" } else { "CONNECTED" };
            let title = if screen.width < 39 { format!("RustDock  /  {connection}") } else { format!("RustDock  /  Applications  /  {connection}") };
            screen.line(&title, Attribute::Bold, if app.error.is_some() { Color::Yellow } else { Color::Cyan })?;
            if let Some(error) = &app.error {
                if !app.loaded {
                    let hint = match runtime {
                        Some(path) => format!("Start: rustdock daemon start --runtime-dir '{}'", path.to_string_lossy().replace('\'', "'\\''")),
                        None => "Start: rustdock daemon start".to_owned(),
                    };
                    screen.line(&hint, Attribute::Bold, Color::Reset)?;
                }
                screen.line(error, Attribute::Reset, Color::Yellow)?;
            }
            if app.loaded && app.rows.is_empty() {
                screen.line("No applications. Run rustdock deploy to get started.", Attribute::Reset, Color::Reset)?;
            } else if app.loaded {
                let width = screen.width;
                let (name, status, health) = if width >= 45 {
                    let name = (width / 3).min(35);
                    (name, width - name - 20, 14)
                } else {
                    let available = width.saturating_sub(6);
                    (available / 3, available / 3, available - 2 * (available / 3))
                };
                let row = |marker, n, s, h| {
                    format!("{marker} {}  {}  {}", cell(n, name), cell(s, status), cell(h, health))
                };
                let selected = app.selected.as_ref().and_then(|n| app.rows.iter().position(|r| &r.name == n)).unwrap_or(0);
                let detail = if screen.height.saturating_sub(screen.y) >= 8 { 4 } else { 0 };
                screen.line(&row(" ", "APPLICATION", "STATUS", "HEALTH"), Attribute::Bold, Color::Reset)?;
                let available = screen.height.saturating_sub(screen.y + detail + 1);
                let start = selected.saturating_sub(available / 2).min(app.rows.len().saturating_sub(available));
                for (index, item) in app.rows.iter().enumerate().skip(start).take(available) {
                    let (marker, attr) = if index == selected { (">", Attribute::Reverse) } else { (" ", Attribute::Reset) };
                    let status = item.activity.as_deref().unwrap_or(&item.status);
                    screen.line(&row(marker, &item.name, status, &item.health), attr, health_color(&item.health))?;
                }
                if detail > 0 {
                    let item = &app.rows[selected];
                    screen.y = screen.height - detail - 1;
                    screen.line(&format!("Selected  {}/{}  ·  {}", selected + 1, app.rows.len(), item.name), Attribute::Bold, Color::Cyan)?;
                    screen.line(&format!("Image     {}", item.image), Attribute::Reset, Color::Reset)?;
                    screen.line(&format!("Container {}", item.status), Attribute::Reset, Color::Reset)?;
                    let checked = item.last_check_seconds.map_or_else(|| "—".to_owned(), |age| format!("{age}s ago"));
                    screen.line(&format!("Health    {}  ·  Checked {checked}", item.health), Attribute::Reset, health_color(&item.health))?;
                }
            }
            let keys = if screen.width < 36 { "↑↓  l Logs  r Sync  q Quit" } else if screen.width < 44 { "↑↓ Select  l Logs  r Refresh  q Quit" } else { "↑↓ / jk Select   l Logs   r Refresh   q Quit" };
            screen.footer(keys)?;
        }
        View::Logs(name) => {
            screen.line(&format!("RustDock  /  Logs  /  {name}"), Attribute::Bold, Color::Cyan)?;
            let notice = if let Some(error) = &app.error {
                let stale = if app.logs.is_empty() { "" } else { " (stale)" };
                Some((format!("Log request failed{stale}: {error}"), Color::Yellow))
            } else if app.in_flight || app.pending {
                Some(("Loading logs…".to_owned(), Color::Reset))
            } else if app.logs.is_empty() {
                Some(("No logs yet.".to_owned(), Color::Reset))
            } else { None };
            let available = app.log_viewport(screen.height);
            let start = app.logs.len().saturating_sub(available).saturating_sub(app.scroll);
            let end = (start + available).min(app.logs.len());
            if let Some((notice, color)) = notice {
                screen.line(&notice, Attribute::Reset, color)?;
            }
            let first = if start == end { 0 } else { start + 1 };
            screen.line(&format!("Lines {first}–{end} / {}  ·  Snapshot", app.logs.len()), Attribute::Bold, Color::Reset)?;
            for line in &app.logs[start..end] {
                screen.line(line, Attribute::Reset, Color::Reset)?;
            }
            let keys = if screen.width < 36 { "↑↓  r Reload  Esc Back  q" } else if screen.width < 45 { "↑↓ Scroll  r Reload  Esc Back  q Quit" } else { "↑↓ / jk Scroll   r Reload   Esc Back   q Quit" };
            screen.footer(keys)?;
        }
    }
    screen.out.flush()
}

/// Run the read-only dashboard until the user quits or a termination signal arrives.
pub fn run(runtime_dir: Option<&Path>) -> Result<(), Box<dyn std::error::Error>> {
    let stop = Arc::new(AtomicBool::new(false));
    let _terminal = Terminal::enter(Arc::clone(&stop))?;
    let (tx, rx) = mpsc::channel();
    let mut app = App::new();
    let mut redraw = true;
    let color = std::env::var_os("NO_COLOR").is_none();
    loop {
        if stop.load(Ordering::Relaxed) { break; }
        while let Ok((generation, reply)) = rx.try_recv() {
            app.receive(generation, reply);
            redraw = true;
        }
        if matches!(app.view, View::List) && !app.in_flight && Instant::now() >= app.next_refresh { app.pending = true; }
        redraw |= app.pending && !app.in_flight;
        app.start_request(runtime_dir, &tx);
        if redraw {
            render(&app, runtime_dir, color)?;
            redraw = false;
        }
        let ready = match event::poll(Duration::from_millis(100)) {
            Ok(ready) => ready,
            Err(error) if error.kind() == io::ErrorKind::Interrupted && stop.load(Ordering::Relaxed) => break,
            Err(error) => return Err(error.into()),
        };
        if !ready { continue; }
        let event = match event::read() {
            Ok(event) => event,
            Err(error) if error.kind() == io::ErrorKind::Interrupted && stop.load(Ordering::Relaxed) => break,
            Err(error) => return Err(error.into()),
        };
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if key.code == KeyCode::Char('q') || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)) { break; }
                redraw = true;
                match key.code {
                    KeyCode::Esc => match app.view { View::List => break, View::Logs(_) => app.switch(View::List) },
                    KeyCode::Char('r') => { if !app.in_flight { app.pending = true; } },
                    KeyCode::Char('l') if matches!(app.view, View::List) => {
                        if let Some(name) = app.selected.clone() { app.logs.clear(); app.switch(View::Logs(name)); }
                    }
                    KeyCode::Up | KeyCode::Char('k') => match app.view { View::List => app.select(-1), View::Logs(_) => app.scroll_logs(1)? },
                    KeyCode::Down | KeyCode::Char('j') => match app.view { View::List => app.select(1), View::Logs(_) => app.scroll_logs(-1)? },
                    _ => {}
                }
            }
            Event::Resize(_, _) => redraw = true,
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipping_sanitizes_controls_and_respects_columns() {
        assert_eq!(clipped("a\x1b[31m界z", 5), "a�[31");
        assert_eq!(clipped("a界z", 3), "a界");
        assert_eq!(clipped("a\u{202e}b", 3), "a�b");
    }

    fn row(name: &str) -> DashboardRow {
        DashboardRow { name: name.into(), image: String::new(), status: String::new(), activity: None, health: String::new(), last_check_seconds: None }
    }

    #[test]
    fn selection_survives_reordering_and_falls_back_when_removed() {
        let mut app = App::new();
        app.replace_rows(vec![row("a"), row("b")]);
        app.select(1);
        app.replace_rows(vec![row("b"), row("a")]);
        assert_eq!(app.selected.as_deref(), Some("b"));
        app.replace_rows(vec![row("a")]);
        assert_eq!(app.selected.as_deref(), Some("a"));
    }
}
