//! `xcom top`: the state of a run, read from its run directory. It needs no
//! running xcom: a live run, a finished one and a dead one all answer.

use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::live::hub::now_ms;
use crate::live::render::{self, Style};
use crate::live::rundir::{self, RunDir};
use crate::live::state::{Snapshot, Status};
use crate::live::terminal::window_size;

pub struct TopArgs {
    pub run: Option<String>,
    pub json: bool,
}

static LEAVE: AtomicBool = AtomicBool::new(false);

const REDRAW_EVERY: Duration = Duration::from_millis(250);

pub fn run(args: TopArgs) -> i32 {
    let found = rundir::runs_root().and_then(|root| rundir::find(&root, args.run.as_deref()));
    let run = match found {
        Ok(run) => run,
        Err(e) => {
            eprintln!("xcom: top: {e:#}");
            return 1;
        }
    };
    let stdout = std::io::stdout();
    if args.json {
        println!(
            "{}",
            serde_json::to_string(&snapshot_of(&run)).unwrap_or_default()
        );
        return 0;
    }
    if stdout.is_terminal() {
        return follow(&run);
    }
    print_frame(&snapshot_of(&run), Style::PLAIN, 100);
    0
}

/// The run as its files say now.
pub fn snapshot_of(run: &RunDir) -> Snapshot {
    let alive = run.is_alive();
    let mut snap = run.fold().snapshot(now_ms(), alive);
    if snap.run_id.is_empty() {
        snap.run_id = run.id().to_string();
    }
    snap
}

fn print_frame(snap: &Snapshot, style: Style, width: usize) {
    let mut out = render::top_screen(snap, width, style, 0).join("\n");
    out.push('\n');
    let _ = std::io::stdout().write_all(out.as_bytes());
}

fn is_live(status: Status) -> bool {
    matches!(status, Status::Starting | Status::Running)
}

/// Redraws on the alternate screen until the run ends or Ctrl-C, then
/// leaves the last frame as plain text.
fn follow(run: &RunDir) -> i32 {
    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        && !matches!(std::env::var("TERM").as_deref(), Ok("dumb") | Err(_));
    let style = Style { color, spin: color };
    if !color && std::env::var("TERM").as_deref().unwrap_or("dumb") == "dumb" {
        print_frame(&snapshot_of(run), Style::PLAIN, 100);
        return 0;
    }
    let _ = crate::signals::forward(&[libc::SIGINT, libc::SIGTERM, libc::SIGHUP], |_| {
        LEAVE.store(true, Ordering::SeqCst)
    });
    write_out("\x1b[?1049h\x1b[?25l");
    let mut tick = 0;
    let last = loop {
        let snap = snapshot_of(run);
        draw(&snap, style, tick);
        if !is_live(snap.status) || LEAVE.load(Ordering::SeqCst) {
            break snap;
        }
        tick += 1;
        std::thread::sleep(REDRAW_EVERY);
    };
    write_out("\x1b[?25h\x1b[?1049l");
    print_frame(
        &last,
        Style::PLAIN,
        window_size(libc::STDOUT_FILENO).map_or(100, |s| s.1 as usize),
    );
    match LEAVE.load(Ordering::SeqCst) {
        true => 130,
        false => 0,
    }
}

fn draw(snap: &Snapshot, style: Style, tick: u64) {
    let (rows, cols) = window_size(libc::STDOUT_FILENO).unwrap_or((24, 100));
    let mut lines = render::top_screen(snap, cols as usize, style, tick);
    lines.push(String::new());
    lines.push("Ctrl-C leaves; the run goes on.".into());
    lines.truncate(rows as usize);
    let mut out = String::from("\x1b[H");
    for line in lines {
        out.push_str(&line);
        out.push_str("\x1b[K\r\n");
    }
    out.push_str("\x1b[J");
    write_out(&out);
}

fn write_out(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}
