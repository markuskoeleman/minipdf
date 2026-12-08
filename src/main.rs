#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(debug_assertions)]
macro_rules! app_log {
    ($($arg:tt)*) => { eprintln!($($arg)*) };
}

#[cfg(not(debug_assertions))]
macro_rules! app_log {
    ($($arg:tt)*) => {{}};
}

mod app;
mod hints;
mod outline;
mod page;
mod paint;
mod search;
mod synthetic_bold;

use std::{error::Error, path::PathBuf};

use mupdf::Document;
use softbuffer::Context;
use winit::event_loop::{ControlFlow, EventLoop};

use app::App;
use outline::convert_outline;

// Release GUI launches should not keep a terminal session attached. When the
// binary is invoked as the command of a terminal emulator (rather than from an
// already-open interactive shell), detaching makes that command process exit
// so the terminal emulator can close its window. An interactive shell itself
// cannot be closed safely by a child process.
#[cfg(all(target_os = "linux", not(debug_assertions)))]
fn detach_release_terminal() {
    let has_tty = unsafe {
        libc::isatty(libc::STDIN_FILENO) == 1
            || libc::isatty(libc::STDOUT_FILENO) == 1
            || libc::isatty(libc::STDERR_FILENO) == 1
    };

    if has_tty {
        // Fork before creating any GUI or MuPDF state. The original process
        // exits so a terminal emulator running minipdf as its command can close;
        // the child becomes a new session and cannot keep the terminal attached.
        unsafe {
            let pid = libc::fork();
            if pid > 0 {
                libc::_exit(0);
            } else if pid == 0 {
                let _ = libc::setsid();
            }
            // If fork fails, continue in the original process; stdio is still
            // redirected below, so the viewer remains silent.
        }
    }
}

#[cfg(not(all(target_os = "linux", not(debug_assertions))))]
fn detach_release_terminal() {}

// Release GUI launches should never write diagnostics to inherited streams,
// including output emitted by native dependencies.
#[cfg(all(unix, not(debug_assertions)))]
fn silence_release_stdio() {
    use std::{
        fs::OpenOptions,
        os::fd::AsRawFd,
    };

    let Ok(null_device) = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")
    else {
        return;
    };

    let fd = null_device.as_raw_fd();
    unsafe {
        let _ = libc::dup2(fd, libc::STDIN_FILENO);
        let _ = libc::dup2(fd, libc::STDOUT_FILENO);
        let _ = libc::dup2(fd, libc::STDERR_FILENO);
    }
}

#[cfg(not(all(unix, not(debug_assertions))))]
fn silence_release_stdio() {}

#[derive(Clone, Copy)]
struct StartupOptions {
    page_index: usize,
    invert_colors: bool,
    bold_text: bool,
    crop_enabled: bool,
    book_view: bool,
}

fn parse_args() -> Result<(PathBuf, StartupOptions), Box<dyn Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = args
        .next()
        .map(PathBuf::from)
        .ok_or("usage: minipdf <file.pdf> [--page N] [--invert] [--bold] [--crop] [--book-view]")?;

    let mut options = StartupOptions {
        page_index: 0,
        invert_colors: false,
        bold_text: false,
        crop_enabled: false,
        book_view: false,
    };

    while let Some(argument) = args.next() {
        match argument.to_string_lossy().as_ref() {
            "--page" => {
                let value = args.next().ok_or("--page requires a one-based page number")?;
                let page = value
                    .to_string_lossy()
                    .parse::<usize>()
                    .map_err(|_| "--page requires a positive integer")?;
                if page == 0 {
                    return Err("--page is one-based and must be at least 1".into());
                }
                options.page_index = page - 1;
            }
            "--invert" => options.invert_colors = true,
            "--bold" => options.bold_text = true,
            "--crop" => options.crop_enabled = true,
            "--book-view" => options.book_view = true,
            other => return Err(format!("unknown argument: {other}").into()),
        }
    }

    Ok((path, options))
}

fn main() {
    detach_release_terminal();
    silence_release_stdio();

    // Rust's default panic hook writes to stderr. Keep it in development builds,
    // but do not emit terminal output from optimized GUI builds.
    #[cfg(not(debug_assertions))]
    std::panic::set_hook(Box::new(|_| {}));

    if let Err(_error) = run() {
        app_log!("minipdf: {_error}");
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let (path, mut startup) = parse_args()?;
    let document = Document::open(path.as_path())?;
    if !document.is_pdf() {
        return Err("input file is not a PDF".into());
    }
    if document.needs_password()? {
        return Err("PDF is password-protected; password entry is not implemented yet".into());
    }
    let page_count = document.page_count()?;
    if page_count <= 0 {
        return Err("PDF contains no pages".into());
    }
    startup.page_index = startup.page_index.min(page_count as usize - 1);

    let outline = convert_outline(document.outlines()?);

    let event_loop = EventLoop::new()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let context = Context::new(event_loop.owned_display_handle())?;

    let mut app = App::new(
        document,
        path,
        page_count as usize,
        context,
        outline,
        startup,
    );
    event_loop.run_app(&mut app)?;
    Ok(())
}
