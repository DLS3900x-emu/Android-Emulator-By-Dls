//! Host-side trace log (`trace.log`): what the VMM did, what the guest
//! touched that is not implemented, and why the VM stopped.

use std::collections::HashSet;
use std::fs::File;
use std::io::Write;
use std::sync::Mutex;
use std::time::Instant;

struct Sink {
    file: Option<File>,
    started: Instant,
    once: HashSet<String>,
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Opens the trace file. Until this is called, messages go to stderr.
pub fn init(path: &std::path::Path) -> std::io::Result<()> {
    let file = File::create(path)?;
    *SINK.lock().unwrap() = Some(Sink { file: Some(file), started: Instant::now(), once: HashSet::new() });
    Ok(())
}

pub fn close() {
    *SINK.lock().unwrap() = None;
}

fn write_line(sink: &mut Option<Sink>, msg: &str) {
    match sink {
        Some(s) => {
            let t = s.started.elapsed().as_secs_f64();
            if let Some(f) = s.file.as_mut() {
                let _ = writeln!(f, "[{t:10.4}] {msg}");
                let _ = f.flush();
            }
        }
        None => eprintln!("{msg}"),
    }
}

/// Logs one line.
pub fn log(msg: impl AsRef<str>) {
    let mut g = SINK.lock().unwrap();
    write_line(&mut g, msg.as_ref());
}

/// Logs one line, but only the first time `key` is seen (for chatty guest behaviour).
pub fn log_once(key: &str, msg: impl AsRef<str>) {
    let mut g = SINK.lock().unwrap();
    if let Some(s) = g.as_mut() {
        if !s.once.insert(key.to_string()) {
            return;
        }
    }
    write_line(&mut g, msg.as_ref());
}

#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => { $crate::log::log(format!($($arg)*)) };
}

#[macro_export]
macro_rules! trace_once {
    ($key:expr, $($arg:tt)*) => { $crate::log::log_once(&$key, format!($($arg)*)) };
}
