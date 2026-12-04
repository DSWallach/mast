//! Linux main-thread stack capture for the freeze watchdog (F9).
//!
//! macOS has `/usr/bin/sample`; Linux has no equivalent that is always there.
//! The preferred path is in-process: the watchdog sends a real-time signal to
//! the frozen main thread, whose handler walks its own stack into a static
//! buffer (no allocation, no locks), and the watchdog thread resolves symbols
//! afterwards. If that is unavailable or the handler does not run within
//! [`HANDLER_TIMEOUT`] (signal blocked, thread in uninterruptible sleep), the
//! capturer falls back to `eu-stack`, then `gdb`, when either is on PATH. With
//! neither, it logs once and writes nothing.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Capturer;

/// Frames kept per capture; deeper stacks are truncated (and say so).
const MAX_FRAMES: usize = 256;
/// How long the watchdog waits for the main thread to run the handler.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(1);
/// How long an external tool may run before it is killed.
const TOOL_TIMEOUT: Duration = Duration::from_secs(15);
/// Offset above `SIGRTMIN` used for the capture signal.
const SIGNAL_OFFSET: libc::c_int = 5;

static ARMED: AtomicBool = AtomicBool::new(false);
static DONE: AtomicBool = AtomicBool::new(false);
static COUNT: AtomicUsize = AtomicUsize::new(0);
static FRAMES: [AtomicUsize; MAX_FRAMES] = [const { AtomicUsize::new(0) }; MAX_FRAMES];
/// One in-process capture at a time (the statics above are shared).
static CAPTURE_LOCK: Mutex<()> = Mutex::new(());
static INSTALLED: OnceLock<Result<libc::c_int, String>> = OnceLock::new();

/// Signal handler: runs on the frozen thread. Only async-signal-safe work:
/// atomics and an unsynchronized unwind into a static buffer.
extern "C" fn on_freeze_signal(_signal: libc::c_int) {
    if !ARMED.swap(false, Ordering::AcqRel) {
        return;
    }
    // SAFETY: reading and restoring this thread's errno slot.
    let errno = unsafe { *libc::__errno_location() };
    let mut count = 0usize;
    // SAFETY: `trace_unsynchronized` takes no lock and does not allocate; the
    // closure only stores into atomics. libgcc on current glibc finds unwind
    // tables via `_dl_find_object`, which is lock-free.
    unsafe {
        backtrace::trace_unsynchronized(|frame| {
            FRAMES[count].store(frame.ip() as usize, Ordering::Relaxed);
            count += 1;
            count < MAX_FRAMES
        });
    }
    COUNT.store(count, Ordering::Release);
    DONE.store(true, Ordering::Release);
    // SAFETY: as above.
    unsafe { *libc::__errno_location() = errno };
}

/// Install the handler once per process. Refuses a signal someone else owns.
fn install() -> Result<libc::c_int, String> {
    INSTALLED
        .get_or_init(|| {
            let signal = libc::SIGRTMIN() + SIGNAL_OFFSET;
            if signal > libc::SIGRTMAX() {
                return Err("no real-time signal available".into());
            }
            // SAFETY: plain sigaction calls with zeroed, then filled, structs.
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(signal, std::ptr::null(), &mut old) != 0 {
                    return Err(format!("sigaction query failed: {}", std::io::Error::last_os_error()));
                }
                if old.sa_sigaction != libc::SIG_DFL {
                    return Err(format!("signal SIGRTMIN+{SIGNAL_OFFSET} already has a handler"));
                }
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = on_freeze_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
                // Restart interrupted syscalls; run on the thread's own (large)
                // stack, not the small overflow altstack.
                action.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut action.sa_mask);
                if libc::sigaction(signal, &action, std::ptr::null_mut()) != 0 {
                    return Err(format!("sigaction install failed: {}", std::io::Error::last_os_error()));
                }
            }
            Ok(signal)
        })
        .clone()
}

/// Signal `thread` and collect the instruction pointers its handler records.
fn sample_thread(thread: libc::pthread_t, signal: libc::c_int) -> Result<(Vec<usize>, bool), String> {
    let _guard = CAPTURE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    DONE.store(false, Ordering::Release);
    COUNT.store(0, Ordering::Release);
    ARMED.store(true, Ordering::Release);
    // SAFETY: `thread` is a live pthread for the capturer's lifetime (the
    // app's main thread, or a test thread kept alive across the call).
    let rc = unsafe { libc::pthread_kill(thread, signal) };
    if rc != 0 {
        ARMED.store(false, Ordering::Release);
        return Err(format!("pthread_kill failed: {}", std::io::Error::from_raw_os_error(rc)));
    }
    let deadline = Instant::now() + HANDLER_TIMEOUT;
    while !DONE.load(Ordering::Acquire) {
        if Instant::now() >= deadline {
            ARMED.store(false, Ordering::Release);
            return Err(format!("main thread did not run the stack handler within {} ms", HANDLER_TIMEOUT.as_millis()));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let count = COUNT.load(Ordering::Acquire);
    let frames = FRAMES[..count].iter().map(|ip| ip.load(Ordering::Relaxed)).collect();
    Ok((frames, count == MAX_FRAMES))
}

/// A resolved symbol: name, and file and line when debug info has them.
type Symbol = (Option<String>, Option<(PathBuf, u32)>);

/// Finds an external tool by program name.
type ToolLookup = Box<dyn Fn(&str) -> Option<PathBuf> + Send>;

struct Frame {
    ip: usize,
    symbols: Vec<Symbol>,
}

/// Resolve on the watchdog thread (allocates; may take a moment the first
/// time while debug info loads; never blocks the main thread).
fn resolve(ips: &[usize]) -> Vec<Frame> {
    ips.iter()
        .enumerate()
        .map(|(index, &ip)| {
            // Return addresses point after the call; look up the call itself.
            let lookup = if index == 0 { ip } else { ip.saturating_sub(1) };
            let mut symbols = Vec::new();
            backtrace::resolve(lookup as *mut std::ffi::c_void, |symbol| {
                let location = symbol.filename().map(Path::to_path_buf).zip(symbol.lineno());
                symbols.push((symbol.name().map(|name| name.to_string()), location));
            });
            Frame { ip, symbols }
        })
        .collect()
}

/// Drop the handler and unwinder frames: everything up to and including the
/// signal handler. Keeps all frames when the handler is not found.
fn trim_handler(frames: Vec<Frame>) -> Vec<Frame> {
    let handler = frames.iter().rposition(|frame| {
        frame
            .symbols
            .iter()
            .any(|(name, _)| name.as_deref().is_some_and(|name| name.contains("on_freeze_signal")))
    });
    match handler {
        Some(index) => frames.into_iter().skip(index + 1).collect(),
        None => frames,
    }
}

fn format_frames(frames: &[Frame], truncated: bool) -> String {
    let mut out = String::from("Call stack (innermost first):\n");
    for (index, frame) in frames.iter().enumerate() {
        if frame.symbols.is_empty() {
            let _ = writeln!(out, "  #{index:<3} {:#018x} <unknown>", frame.ip);
            continue;
        }
        for (inline, (name, location)) in frame.symbols.iter().enumerate() {
            let name = name.as_deref().unwrap_or("<unknown>");
            if inline == 0 {
                let _ = writeln!(out, "  #{index:<3} {:#018x} {name}", frame.ip);
            } else {
                let _ = writeln!(out, "       (inlined)          {name}");
            }
            if let Some((file, line)) = location {
                let _ = writeln!(out, "             at {}:{line}", file.display());
            }
        }
    }
    if truncated {
        let _ = writeln!(out, "  ... truncated at {MAX_FRAMES} frames");
    }
    out
}

/// External debuggers, in preference order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tool {
    EuStack,
    Gdb,
}

impl Tool {
    pub const ALL: [Tool; 2] = [Tool::EuStack, Tool::Gdb];

    pub fn program(self) -> &'static str {
        match self {
            Tool::EuStack => "eu-stack",
            Tool::Gdb => "gdb",
        }
    }

    fn args(self, pid: u32) -> Vec<String> {
        match self {
            // `-1`: only the first thread (the main thread).
            Tool::EuStack => vec!["-1".into(), "-p".into(), pid.to_string()],
            Tool::Gdb => vec![
                "--batch".into(),
                "-nx".into(),
                "-p".into(),
                pid.to_string(),
                "-ex".into(),
                "thread 1".into(),
                "-ex".into(),
                "bt".into(),
            ],
        }
    }
}

/// One way to capture, in the order tried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Method {
    InProcess,
    Tool(Tool, PathBuf),
}

impl Method {
    fn label(&self) -> String {
        match self {
            Method::InProcess => format!("in-process signal (SIGRTMIN+{SIGNAL_OFFSET})"),
            Method::Tool(tool, path) => format!("{} ({})", tool.program(), path.display()),
        }
    }
}

/// Capture path selection: in-process first when available, then each tool
/// `find` locates. Empty means nothing can capture.
pub fn select_methods(in_process: bool, find: &dyn Fn(&str) -> Option<PathBuf>) -> Vec<Method> {
    let mut methods = Vec::new();
    if in_process {
        methods.push(Method::InProcess);
    }
    methods.extend(
        Tool::ALL
            .into_iter()
            .filter_map(|tool| find(tool.program()).map(|path| Method::Tool(tool, path))),
    );
    methods
}

/// A tool on PATH (or the login-shell PATH), as an absolute path.
pub fn find_on_path(program: &str) -> Option<PathBuf> {
    let path = mast_harness::resolve_program(program);
    path.is_absolute().then_some(path)
}

fn run_tool(tool: Tool, program: &Path, pid: u32) -> Result<String, String> {
    let mut child = mast_harness::command(program)
        .args(tool.args(pid))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not run {}: {error}", tool.program()))?;
    let deadline = Instant::now() + TOOL_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{} timed out after {} s", tool.program(), TOOL_TIMEOUT.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(error) => return Err(format!("waiting for {}: {error}", tool.program())),
        }
    }
    let output = child.wait_with_output().map_err(|error| error.to_string())?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if output.status.success() && !stdout.trim().is_empty() {
        return Ok(stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr: String = stderr.trim().chars().take(400).collect();
    let ptrace = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
        .map(|value| format!(" (kernel.yama.ptrace_scope={})", value.trim()))
        .unwrap_or_default();
    Err(format!("{} exited {}{ptrace}: {stderr}", tool.program(), output.status))
}

/// Where the in-process path sends its signal.
#[derive(Clone, Copy)]
struct Target {
    thread: libc::pthread_t,
    tid: libc::pid_t,
}

/// Linux [`Capturer`]: in-process signal sampling, then `eu-stack`, then `gdb`.
pub struct LinuxCapturer {
    target: Option<Target>,
    find: ToolLookup,
    logged_no_method: bool,
}

impl LinuxCapturer {
    /// Capture the calling thread. Call on the main thread.
    pub fn for_current_thread() -> Self {
        // SAFETY: both calls only read the calling thread's identity.
        let target = unsafe { Target { thread: libc::pthread_self(), tid: libc::syscall(libc::SYS_gettid) as libc::pid_t } };
        let in_process = match install() {
            Ok(_) => Some(target),
            Err(error) => {
                tracing::warn!(%error, "freeze watchdog: in-process stack capture unavailable");
                None
            }
        };
        Self { target: in_process, find: Box::new(find_on_path), logged_no_method: false }
    }

    /// Tests: no in-process target and a custom tool lookup.
    pub fn with_lookup(find: impl Fn(&str) -> Option<PathBuf> + Send + 'static) -> Self {
        Self { target: None, find: Box::new(find), logged_no_method: false }
    }

    fn try_method(&self, method: &Method, pid: u32) -> Result<(Option<libc::pid_t>, String), String> {
        match method {
            Method::InProcess => {
                let target = self.target.ok_or("no in-process target")?;
                let signal = install()?;
                let (ips, truncated) = sample_thread(target.thread, signal)?;
                let frames = trim_handler(resolve(&ips));
                Ok((Some(target.tid), format_frames(&frames, truncated)))
            }
            Method::Tool(tool, path) => run_tool(*tool, path, pid).map(|out| (None, out)),
        }
    }
}

impl Capturer for LinuxCapturer {
    fn capture(&mut self, pid: u32, path: &Path) -> bool {
        let methods = select_methods(self.target.is_some(), &*self.find);
        if methods.is_empty() {
            if !self.logged_no_method {
                self.logged_no_method = true;
                tracing::warn!(
                    "freeze watchdog: no stack capture method on Linux (in-process capture unavailable; \
                     eu-stack and gdb not found on PATH); freezes are logged without stacks"
                );
            }
            return false;
        }
        for method in &methods {
            match self.try_method(method, pid) {
                Ok((tid, body)) => {
                    let text = format!("{}\n{body}", super::capture_header(pid, tid, &method.label()));
                    return match std::fs::write(path, text) {
                        Ok(()) => true,
                        Err(error) => {
                            tracing::warn!(%error, path = %path.display(), "freeze watchdog: could not write stack");
                            false
                        }
                    };
                }
                Err(error) => {
                    tracing::warn!(method = %method.label(), %error, "freeze watchdog: stack capture method failed");
                }
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn selection_prefers_in_process_then_eu_stack_then_gdb() {
        let both = |name: &str| Some(PathBuf::from(format!("/usr/bin/{name}")));
        assert_eq!(
            select_methods(true, &both),
            vec![
                Method::InProcess,
                Method::Tool(Tool::EuStack, "/usr/bin/eu-stack".into()),
                Method::Tool(Tool::Gdb, "/usr/bin/gdb".into()),
            ]
        );
        let gdb_only = |name: &str| (name == "gdb").then(|| PathBuf::from("/opt/gdb"));
        assert_eq!(select_methods(false, &gdb_only), vec![Method::Tool(Tool::Gdb, "/opt/gdb".into())]);
        assert_eq!(select_methods(true, &|_: &str| None), vec![Method::InProcess]);
        assert!(select_methods(false, &|_: &str| None).is_empty());
    }

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn no_method_logs_once_and_writes_nothing() {
        let buf = SharedBuf::default();
        let writer = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("freeze-20261204-120000.txt");
        tracing::subscriber::with_default(subscriber, || {
            let mut capturer = LinuxCapturer::with_lookup(|_| None);
            for _ in 0..3 {
                assert!(!capturer.capture(std::process::id(), &path));
            }
        });
        let logs = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        assert_eq!(logs.matches("no stack capture method").count(), 1, "{logs}");
        assert!(!path.exists());
    }

    #[test]
    fn failing_tool_falls_through_without_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("freeze.txt");
        // `false` exists everywhere and fails; stands in for a broken debugger.
        let fake = find_on_path("false").expect("false on PATH");
        let mut capturer = LinuxCapturer::with_lookup(move |name| (name == "eu-stack").then(|| fake.clone()));
        assert!(!capturer.capture(std::process::id(), &path));
        assert!(!path.exists());
    }

    #[inline(never)]
    fn spin_for_capture_test(stop: &AtomicBool, ready: &AtomicBool) {
        ready.store(true, Ordering::Release);
        while !stop.load(Ordering::Acquire) {
            std::hint::spin_loop();
        }
    }

    #[test]
    fn in_process_capture_records_the_target_threads_stack() {
        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (thread_stop, thread_ready) = (stop.clone(), ready.clone());
        let spinner = std::thread::spawn(move || {
            tx.send(LinuxCapturer::for_current_thread()).unwrap();
            spin_for_capture_test(&thread_stop, &thread_ready);
        });
        let mut capturer = rx.recv().unwrap();
        while !ready.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("freeze-20261204-120000.txt");
        let ok = capturer.capture(std::process::id(), &path);
        stop.store(true, Ordering::Release);
        spinner.join().unwrap();
        assert!(ok, "in-process capture failed");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("in-process signal"), "{text}");
        assert!(text.contains("Call stack"), "{text}");
        assert!(text.contains("spin_for_capture_test"), "{text}");
        assert!(!text.contains("on_freeze_signal"), "handler frames are trimmed: {text}");
    }
}
