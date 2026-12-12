//! The terminal side of the live view: which mode this terminal gets, the
//! pinned block (`docs/live-view.md`, "How (a) does not fight the command's
//! output"), and the loud line.
//!
//! The block lives in the bottom rows of the screen. A scroll region keeps
//! the command's output above them, so xcom never reads or carries that
//! output: the command writes to the terminal itself and keeps its colours
//! and its `isatty`.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use super::hub::Hub;
use super::render::{self, Style};

/// Fewer rows or columns than this get plain lines, not a block.
pub const MIN_ROWS: u16 = 12;
pub const MIN_COLS: u16 = 40;

const REDRAW_EVERY: Duration = Duration::from_millis(250);
const PLAIN_EVERY: Duration = Duration::from_secs(10);

/// What decides the mode. Gathered once, so the rule is a pure function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Env {
    pub tty: bool,
    pub term: Option<String>,
    pub no_color: bool,
    pub size: Option<(u16, u16)>,
    pub quiet: bool,
}

impl Env {
    /// Looks at standard error and the environment. `NO_COLOR` counts when
    /// it is set and not empty (no-color.org).
    pub fn detect(quiet: bool) -> Env {
        let stderr = std::io::stderr();
        Env {
            tty: stderr.is_terminal(),
            term: std::env::var("TERM").ok(),
            no_color: std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
            size: window_size(libc::STDERR_FILENO),
            quiet,
        }
    }

    pub fn can_move_cursor(&self) -> bool {
        self.tty && !matches!(self.term.as_deref(), None | Some("") | Some("dumb"))
    }

    /// True when a line may carry colour.
    pub fn color(&self) -> bool {
        self.can_move_cursor() && !self.no_color
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The block under the output; colour and a spinner when `fancy`.
    Pinned { fancy: bool },
    /// One line every few seconds, for a terminal that cannot hold a block.
    Plain,
    /// Nothing live.
    Off,
}

/// Which mode a terminal gets.
pub fn choose(env: &Env) -> Mode {
    if env.quiet || !env.tty {
        return Mode::Off;
    }
    let roomy = env
        .size
        .is_some_and(|(rows, cols)| rows >= MIN_ROWS && cols >= MIN_COLS);
    match (env.can_move_cursor(), roomy) {
        (true, true) => Mode::Pinned {
            fancy: !env.no_color,
        },
        _ => Mode::Plain,
    }
}

/// The style a mode draws with.
pub fn style_of(mode: Mode) -> Style {
    match mode {
        Mode::Pinned { fancy } => Style {
            color: fancy,
            spin: fancy,
        },
        Mode::Plain | Mode::Off => Style::PLAIN,
    }
}

/// How xcom writes a line that must be seen.
#[derive(Debug, Clone, Copy)]
pub struct Console {
    pub color: bool,
    /// Standard error is a terminal that takes cursor controls.
    pub cursor: bool,
}

impl Console {
    pub fn of(env: &Env) -> Console {
        Console {
            color: env.color(),
            cursor: env.can_move_cursor(),
        }
    }

    /// One write, so the redraw of the block cannot cut into the line. On a
    /// terminal the line is cleared first: cargo leaves its progress bar on
    /// the cursor's line with the cursor at its start, and a message written
    /// there would sit on top of what is left of the bar.
    pub fn loud(&self, text: &str) {
        let _ = std::io::stderr().write_all(self.loud_text(text).as_bytes());
    }

    fn loud_text(&self, text: &str) -> String {
        let erase = if self.cursor { "\r\x1b[2K" } else { "" };
        match self.color {
            true => format!("{erase}\x1b[1;31m{text}\x1b[0m\n"),
            false => format!("{erase}{text}\n"),
        }
    }
}

pub fn window_size(fd: i32) -> Option<(u16, u16)> {
    // SAFETY: TIOCGWINSZ only writes a `winsize` through the pointer.
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0;
    (ok && size.ws_row > 0 && size.ws_col > 0).then_some((size.ws_row, size.ws_col))
}

/// The rows the block holds, as `rows << 16 | height`; 0 when none. A panic
/// hook and `Drop` read it, so the terminal comes back whichever way the
/// run ends. SIGKILL cannot be caught: it leaves the region set until the next xcom
/// run draws (every redraw resets the region first) or the user runs `reset`.
static PINNED: AtomicU32 = AtomicU32::new(0);

fn pin_sequence(rows: u16, height: u16) -> String {
    let top = rows - height;
    // Room for the block, then the region above it; setting the region
    // homes the cursor, so it is saved first and restored after.
    // A run that SIGKILL ended left its region set, and the newlines below
    // would scroll inside it. Reset first: the cursor is saved around it,
    // because it homes the cursor.
    format!(
        "\x1b7\x1b[r\x1b8{}\x1b[{height}A\x1b7\x1b[1;{top}r\x1b8",
        "\n".repeat(height as usize)
    )
}

fn frame_sequence(lines: &[String], rows: u16, height: u16) -> String {
    let top = rows - height;
    let mut out = format!("\x1b7\x1b[r\x1b[1;{top}r");
    for (i, line) in lines.iter().enumerate() {
        out.push_str(&format!(
            "\x1b[{};1H\x1b[2K{line}\x1b[0m",
            top + 1 + i as u16
        ));
    }
    out.push_str("\x1b8");
    out
}

fn unpin_sequence(rows: u16, height: u16) -> String {
    let top = rows - height;
    format!("\x1b7\x1b[r\x1b[{};1H\x1b[J\x1b8", top + 1)
}

fn write_terminal(text: &str) {
    let _ = std::io::stderr().write_all(text.as_bytes());
}

/// Gives the terminal back if a block is on it. Safe to call twice.
pub fn restore_terminal() {
    let held = PINNED.swap(0, Ordering::SeqCst);
    if held != 0 {
        write_terminal(&unpin_sequence((held >> 16) as u16, (held & 0xffff) as u16));
    }
}

fn install_panic_restore() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            previous(info);
        }));
    });
}

/// The live part of a run: a thread that redraws the block or prints the
/// plain line, until `finish`.
pub struct LiveView {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl LiveView {
    /// `machines` is how many rows the run has, which fixes the height.
    pub fn start(hub: Arc<Hub>, mode: Mode, machines: usize) -> LiveView {
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = match mode {
            Mode::Off => None,
            Mode::Plain => Some(std::thread::spawn(move || plain_loop(&hub, &flag))),
            Mode::Pinned { fancy } => {
                install_panic_restore();
                let style = style_of(Mode::Pinned { fancy });
                Some(std::thread::spawn(move || {
                    pinned_loop(&hub, &flag, style, machines)
                }))
            }
        };
        LiveView { stop, thread }
    }

    /// Stops the redraw and takes the block off the screen. The cursor is
    /// back where the command left it.
    pub fn finish(mut self) {
        self.stop_now();
    }

    fn stop_now(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        restore_terminal();
    }
}

impl Drop for LiveView {
    fn drop(&mut self) {
        self.stop_now();
    }
}

/// Sleeps `total` in short steps, returning early once `stop` is set.
fn sleep_until_stopped(stop: &AtomicBool, total: Duration) {
    let step = Duration::from_millis(50);
    let mut slept = Duration::ZERO;
    while slept < total && !stop.load(Ordering::SeqCst) {
        std::thread::sleep(step);
        slept += step;
    }
}

fn plain_loop(hub: &Hub, stop: &AtomicBool) {
    let mut last = String::new();
    while !stop.load(Ordering::SeqCst) {
        sleep_until_stopped(stop, PLAIN_EVERY);
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let line = render::plain_line(&hub.snapshot());
        if line != last {
            let _ = std::io::stderr().write_all(format!("{line}\n").as_bytes());
            last = line;
        }
    }
}

fn pinned_loop(hub: &Hub, stop: &AtomicBool, style: Style, machines: usize) {
    let height = render::block_height(machines) as u16;
    let mut size = window_size(libc::STDERR_FILENO);
    let mut pinned = size.and_then(|(rows, _)| pin(rows, height));
    let mut tick = 0u64;
    while !stop.load(Ordering::SeqCst) {
        let now = window_size(libc::STDERR_FILENO);
        if now != size {
            // The terminal was resized: take the block off and put it back.
            restore_terminal();
            size = now;
            pinned = size.and_then(|(rows, _)| pin(rows, height));
        }
        if let (Some((rows, _)), Some(cols)) = (pinned, size.map(|s| s.1)) {
            let lines = render::block(
                &hub.snapshot(),
                (cols as usize, height as usize),
                style,
                tick,
            );
            write_terminal(&frame_sequence(&lines, rows, height));
        }
        tick += 1;
        sleep_until_stopped(stop, REDRAW_EVERY);
    }
}

/// Reserves the rows, if the terminal has room for them.
fn pin(rows: u16, height: u16) -> Option<(u16, u16)> {
    if rows < height + 6 {
        return None;
    }
    PINNED.store(u32::from(rows) << 16 | u32::from(height), Ordering::SeqCst);
    write_terminal(&pin_sequence(rows, height));
    Some((rows, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Env {
        Env {
            tty: true,
            term: Some("xterm-256color".into()),
            no_color: false,
            size: Some((40, 120)),
            quiet: false,
        }
    }

    #[test]
    fn a_terminal_gets_the_pinned_block_in_colour() {
        assert_eq!(choose(&env()), Mode::Pinned { fancy: true });
        assert!(env().color());
    }

    #[test]
    fn standard_error_that_is_not_a_terminal_gets_nothing_live() {
        let piped = Env {
            tty: false,
            ..env()
        };
        assert_eq!(choose(&piped), Mode::Off);
        assert!(!piped.color());
    }

    #[test]
    fn quiet_gets_nothing_live_even_on_a_terminal() {
        assert_eq!(
            choose(&Env {
                quiet: true,
                ..env()
            }),
            Mode::Off
        );
    }

    #[test]
    fn no_color_keeps_the_block_and_drops_colour_and_motion() {
        let plain = Env {
            no_color: true,
            ..env()
        };
        assert_eq!(choose(&plain), Mode::Pinned { fancy: false });
        assert_eq!(style_of(choose(&plain)), Style::PLAIN);
        assert!(!plain.color());
    }

    #[test]
    fn a_dumb_or_unknown_or_small_terminal_gets_plain_lines() {
        for term in [Some("dumb"), Some(""), None] {
            let e = Env {
                term: term.map(String::from),
                ..env()
            };
            assert_eq!(choose(&e), Mode::Plain, "{term:?}");
            assert!(!e.color());
        }
        for size in [Some((11, 120)), Some((40, 39)), None] {
            assert_eq!(choose(&Env { size, ..env() }), Mode::Plain, "{size:?}");
        }
    }

    #[test]
    fn pinning_scrolls_makes_the_region_and_comes_back_to_the_cursor() {
        assert!(
            pin_sequence(30, 5).ends_with("\n\n\n\n\n\x1b[5A\x1b7\x1b[1;25r\x1b8"),
            "{:?}",
            pin_sequence(30, 5)
        );
    }

    #[test]
    fn pinning_and_every_frame_first_clear_a_region_a_killed_run_left_behind() {
        // SIGKILL leaves the region set. A reset before the new region repairs
        // it; pinning saves the cursor around the reset, which homes it.
        assert!(pin_sequence(30, 5).starts_with("\x1b7\x1b[r\x1b8"));
        let frame = frame_sequence(&["a".into()], 30, 1);
        assert!(frame.starts_with("\x1b7\x1b[r\x1b[1;29r"), "{frame:?}");
    }

    #[test]
    fn a_frame_is_one_string_that_saves_and_restores_the_cursor() {
        let frame = frame_sequence(&["a".into(), "b".into()], 30, 2);
        assert!(frame.starts_with("\x1b7\x1b[r\x1b[1;28r"), "{frame:?}");
        assert!(frame.contains("\x1b[29;1H\x1b[2Ka\x1b[0m"), "{frame:?}");
        assert!(frame.contains("\x1b[30;1H\x1b[2Kb\x1b[0m"), "{frame:?}");
        assert!(frame.ends_with("\x1b8"), "{frame:?}");
        assert!(frame.len() < 4096);
    }

    #[test]
    fn unpinning_resets_the_region_and_clears_only_the_block_rows() {
        assert_eq!(unpin_sequence(30, 5), "\x1b7\x1b[r\x1b[26;1H\x1b[J\x1b8");
    }

    #[test]
    fn a_loud_line_clears_the_line_it_lands_on_only_on_a_terminal() {
        let tty = Console {
            color: true,
            cursor: true,
        };
        assert_eq!(tty.loud_text("x"), "\r\x1b[2K\x1b[1;31mx\x1b[0m\n");
        let no_colour = Console {
            color: false,
            cursor: true,
        };
        assert_eq!(no_colour.loud_text("x"), "\r\x1b[2Kx\n");
        let piped = Console {
            color: false,
            cursor: false,
        };
        assert_eq!(piped.loud_text("x"), "x\n");
    }

    #[test]
    fn a_terminal_too_short_for_the_block_is_left_alone() {
        assert_eq!(pin(8, 5), None);
        assert_eq!(PINNED.load(Ordering::SeqCst), 0);
    }
}
