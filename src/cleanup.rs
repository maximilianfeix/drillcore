//! What has to be undone when the program ends early, for example with Ctrl-C.
//!
//! Exports and unpacked archives are not listed here. They are files without a name, which the system
//! removes when the program ends for any reason.

use std::{
    fs,
    path::PathBuf,
    process::Child,
    sync::{Mutex, MutexGuard, PoisonError},
};

#[derive(Default)]
pub struct Unfinished {
    /// The engine that exports an image
    pub engine: Option<Child>,
    /// The file that is being extracted
    pub file: Option<PathBuf>,
    /// Whether the interface has taken over the terminal
    pub screen: bool,
}

static UNFINISHED: Mutex<Unfinished> = Mutex::new(Unfinished { engine: None, file: None, screen: false });

pub fn unfinished() -> MutexGuard<'static, Unfinished> {
    UNFINISHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Cleans up on Ctrl-C and when the system asks the program to end.
#[cfg(unix)]
pub fn install() {
    use signal_hook::{
        consts::{SIGHUP, SIGINT, SIGTERM},
        iterator::Signals,
    };
    // Whoever started the program with `nohup` or in the background wants some signals to be ignored.
    let status = fs::read_to_string("/proc/self/status").unwrap_or_default();
    let ignored = status.lines().find_map(|line| line.strip_prefix("SigIgn:"));
    let ignored = ignored.and_then(|mask| u64::from_str_radix(mask.trim(), 16).ok());
    let wanted = [SIGINT, SIGTERM, SIGHUP].into_iter().filter(|&signal| match ignored {
        Some(mask) => mask >> (signal - 1) & 1 == 0,
        // macOS does not tell. Without a handler `nohup` works.
        None => signal != SIGHUP,
    });
    if let Ok(mut signals) = Signals::new(wanted) {
        std::thread::spawn(move || signals.forever().next().map(|_| exit(130)));
    }
}

/// Cleans up on Ctrl-C and when the system asks the program to end.
#[cfg(not(unix))]
pub fn install() {
    let _ = ctrlc::set_handler(|| exit(130));
}

/// Ends the program, even if other threads are busy.
pub fn exit(code: i32) -> ! {
    // The lock is held to the end, so that no other thread starts something new.
    let mut unfinished = unfinished();
    if let Some(engine) = &mut unfinished.engine {
        let _ = engine.kill();
        let _ = engine.wait();
    }
    if let Some(file) = &unfinished.file {
        let _ = fs::remove_file(file);
    }
    if unfinished.screen {
        crate::tui::leave();
    }
    std::process::exit(code)
}
