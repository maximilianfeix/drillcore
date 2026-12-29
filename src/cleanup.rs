//! What has to be undone when the program ends early, for example with Ctrl-C.
//!
//! Unpacked archives are not listed here. They are files without a name, which the system removes when
//! the program ends for any reason.

use std::{
    fs,
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError},
};

#[derive(Default)]
pub struct Unfinished {
    /// The file that is being extracted
    pub file: Option<PathBuf>,
}

static UNFINISHED: Mutex<Unfinished> = Mutex::new(Unfinished { file: None });

pub fn unfinished() -> MutexGuard<'static, Unfinished> {
    UNFINISHED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Cleans up on Ctrl-C and when the system asks the program to end.
pub fn install() {
    let _ = ctrlc::set_handler(|| exit(130));
}

/// Ends the program, even if other threads are busy.
pub fn exit(code: i32) -> ! {
    // The lock is held to the end, so that no other thread starts something new.
    let unfinished = unfinished();
    if let Some(file) = &unfinished.file {
        let _ = fs::remove_file(file);
    }
    std::process::exit(code)
}
