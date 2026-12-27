//! Running `extract` in a separate, limited process (PLAN.md §6.3).
//!
//! Document parsers are big and handle untrusted bytes; a malformed PDF can
//! loop, eat memory or crash. So the caller reads the file itself and hands
//! the bytes to `whereti-extract.exe`, which:
//! - runs inside a Job Object: 512 MB memory cap, killed when the job closes;
//! - runs at below-normal priority with no window;
//! - is killed after a timeout.
//!
//! - starts with a restricted token (see `spawn`), so it cannot read what
//!   only its caller (SYSTEM, or one user) may, then gives up the rest of
//!   its rights itself (`lockdown`) before reading a byte.
//!
//! Wire format: bytes on stdin, `--ext <ext> --max <chars> --budget <ms>`
//! on the command line. Exit code 0 → stdout is `T` or `F` (truncated)
//! followed by UTF-8 text. Other codes map to `ExtractError`; stderr holds
//! the detail.

use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{extract, ExtractError, Extracted};

const EXIT_UNSUPPORTED: i32 = 2;
const EXIT_PROTECTED: i32 = 3;
const EXIT_DAMAGED: i32 = 4;
/// The worker could not give up its rights: it reads nothing.
const EXIT_LOCKDOWN: i32 = 5;

/// Gives up what the worker inherits from the SYSTEM service before it reads
/// a single byte of a document: every privilege (bar traversing folders),
/// and its integrity drops to Low. A document that took over a parser then
/// can write no file or registry key the user or the system uses, cannot
/// touch the service or any other process, and cannot use SYSTEM's
/// privileges (debug, impersonate, load drivers, take ownership...). The
/// installer also blocks the worker's network access in Windows Firewall.
fn lockdown() -> Result<(), String> {
    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, LUID, ERROR_NOT_ALL_ASSIGNED, HANDLE};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, AllocateAndInitializeSid, FreeSid, GetTokenInformation, LookupPrivilegeValueW,
        SetTokenInformation, TokenIntegrityLevel, TokenPrivileges, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, SE_PRIVILEGE_REMOVED,
        SID_AND_ATTRIBUTES, SID_IDENTIFIER_AUTHORITY, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::SystemServices::{SECURITY_MANDATORY_LOW_RID, SE_GROUP_INTEGRITY};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let err = |what: &str| format!("{what}: {}", std::io::Error::last_os_error());
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: our own process token, closed below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_ADJUST_DEFAULT | TOKEN_QUERY, &mut token) } == 0 {
        return Err(err("open token"));
    }
    struct Close(HANDLE);
    impl Drop for Close {
        fn drop(&mut self) {
            // SAFETY: a handle we opened.
            unsafe { CloseHandle(self.0) };
        }
    }
    let _close = Close(token);

    // 1. every privilege removed for good, except passing through folders
    // (kept enabled, as Windows has it: without it every folder on a path
    // would need its own right to pass through)
    let mut needed = 0u32;
    // SAFETY: size query, then a buffer of that size.
    unsafe { GetTokenInformation(token, TokenPrivileges, std::ptr::null_mut(), 0, &mut needed) };
    let mut buf = vec![0u64; (needed as usize).div_ceil(8) + 1];
    // SAFETY: the buffer is at least `needed` bytes and 8-aligned.
    if unsafe { GetTokenInformation(token, TokenPrivileges, buf.as_mut_ptr().cast(), needed, &mut needed) } == 0 {
        return Err(err("read privileges"));
    }
    let mut keep = LUID { LowPart: 0, HighPart: 0 };
    let name: Vec<u16> = "SeChangeNotifyPrivilege".encode_utf16().chain([0]).collect();
    // SAFETY: a NUL-terminated name.
    unsafe { LookupPrivilegeValueW(std::ptr::null(), name.as_ptr(), &mut keep) };
    // SAFETY: TOKEN_PRIVILEGES as Windows wrote it: a count, then that many entries.
    let privs = unsafe { &mut *(buf.as_mut_ptr() as *mut TOKEN_PRIVILEGES) };
    let entries: &mut [LUID_AND_ATTRIBUTES] =
        // SAFETY: `PrivilegeCount` entries follow the count, inside `buf`.
        unsafe { std::slice::from_raw_parts_mut(privs.Privileges.as_mut_ptr(), privs.PrivilegeCount as usize) };
    let mut removed = 0u32;
    for e in entries.iter_mut() {
        if e.Luid.LowPart == keep.LowPart && e.Luid.HighPart == keep.HighPart {
            e.Attributes = SE_PRIVILEGE_ENABLED;
        } else {
            e.Attributes = SE_PRIVILEGE_REMOVED;
            removed += 1;
        }
    }
    if removed > 0 {
        // SAFETY: the list Windows gave us, each entry marked.
        let ok = unsafe { AdjustTokenPrivileges(token, 0, privs, 0, std::ptr::null_mut(), std::ptr::null_mut()) };
        // SAFETY: plain read of the thread's last error.
        if ok == 0 || unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
            return Err(err("remove privileges"));
        }
    }

    // 2. integrity down to Low (a process may always lower its own)
    let authority = SID_IDENTIFIER_AUTHORITY { Value: [0, 0, 0, 0, 0, 16] };
    let mut sid = std::ptr::null_mut();
    // SAFETY: the mandatory label authority with one sub-authority; freed below.
    if unsafe { AllocateAndInitializeSid(&authority, 1, SECURITY_MANDATORY_LOW_RID as u32, 0, 0, 0, 0, 0, 0, 0, &mut sid) } == 0 {
        return Err(err("low integrity SID"));
    }
    let label = TOKEN_MANDATORY_LABEL { Label: SID_AND_ATTRIBUTES { Sid: sid, Attributes: SE_GROUP_INTEGRITY as u32 } };
    let size = std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + 12;
    // SAFETY: a valid label for our own token; the SID lives until FreeSid.
    let ok = unsafe { SetTokenInformation(token, TokenIntegrityLevel, (&label as *const TOKEN_MANDATORY_LABEL).cast(), size) };
    // SAFETY: the SID we allocated.
    unsafe { FreeSid(sid) };
    if ok == 0 {
        return Err(err("lower integrity"));
    }
    Ok(())
}

/// Worker side: the whole `main` of whereti-extract.exe.
pub fn serve_stdio() -> i32 {
    // before reading anything (the service writes stdin only once this
    // process is inside its job; parsing starts after this)
    if let Err(e) = lockdown() {
        eprintln!("whereti-extract: {e}");
        return EXIT_LOCKDOWN;
    }
    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    // for the tests: after the lockdown, writing a file must be refused
    if let Some(probe) = arg("--probe-lockdown") {
        return match std::fs::write(&probe, b"x") {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => 0,
            _ => 1,
        };
    }
    // for the tests: with the restricted token, a file only its user may
    // read must be refused too
    if let Some(probe) = arg("--probe-read") {
        return match std::fs::read(&probe) {
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => 0,
            _ => 1,
        };
    }
    // what Windows' OCR, picture and PDF code can do from here
    if args.iter().any(|a| a == "--probe-sandbox") {
        let _ = std::io::stdout().lock().write_all(crate::ocr::probe().as_bytes());
        return 0;
    }
    // the caller's time: slow work stops in time to hand back what it has
    let budget = arg("--budget").and_then(|m| m.parse::<u64>().ok()).map(Duration::from_millis);
    if let Some(budget) = budget {
        crate::set_deadline(Some(std::time::Instant::now() + budget));
    }
    if let Some(langs) = arg("--ocr-lang") {
        crate::set_ocr_languages(&langs.split(',').map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>());
    }
    let given = args.iter().any(|a| a == "--given");
    if let Some(model) = arg("--tags") {
        return serve_tags(Model::new(&model, given));
    }
    if let (Some(model), Some(tokenizer)) = (arg("--embed"), arg("--tokenizer")) {
        let model = Model::new(&model, given);
        let tokenizer = Model::new(&tokenizer, given);
        return serve_embed(model, tokenizer);
    }
    // one extraction from here: what a slow reader has so far goes back
    // should it still be busy a little after its budget
    let partial = crate::Partial::default();
    if let Some(budget) = budget {
        answer_late(budget, partial.clone());
    }
    crate::keep_partial(Some(partial));
    if args.iter().any(|a| a == "--mailbox") {
        let max = arg("--max").and_then(|m| m.parse().ok()).unwrap_or(1_000_000);
        // the file's handle comes first on stdin (put into this process by
        // the service once it is inside its job)
        let mut h = [0u8; 8];
        if std::io::stdin().lock().read_exact(&mut h).is_err() {
            return EXIT_DAMAGED;
        }
        return serve_mailbox(u64::from_le_bytes(h) as usize, max);
    }
    let ext = arg("--ext").unwrap_or_default();
    let max = arg("--max").and_then(|m| m.parse().ok()).unwrap_or(1_000_000);

    let mut bytes = Vec::new();
    if std::io::stdin().lock().read_to_end(&mut bytes).is_err() {
        return EXIT_DAMAGED;
    }
    let result =
        whereti_guard::guarded(|| extract(&ext, &bytes, max)).unwrap_or_else(|| Err(ExtractError::Damaged("the parser failed".into())));
    answer(result)
}

/// Taken by whoever answers for the worker: its main thread, or the late
/// answer (`answer_late`), which ends the process holding it. `true` once
/// the main thread has its answer.
static ANSWERING: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

/// Writes an extraction's answer (see the module comment); the exit code.
fn answer(result: Result<Extracted, ExtractError>) -> i32 {
    // the late answer may be on its way out: then this waits for the end
    let mut answering = ANSWERING.lock().unwrap_or_else(|e| e.into_inner());
    *answering = true;
    match result {
        Ok(e) => {
            write_text(&e);
            0
        }
        Err(ExtractError::Unsupported) => EXIT_UNSUPPORTED,
        Err(ExtractError::Protected) => EXIT_PROTECTED,
        Err(ExtractError::Damaged(msg)) => {
            eprint!("{msg}");
            EXIT_DAMAGED
        }
    }
}

/// `T` or `F` (truncated), then the text, on stdout.
fn write_text(e: &Extracted) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(if e.truncated { b"T" } else { b"F" });
    let _ = out.write_all(e.text.as_bytes());
    let _ = out.flush();
}

/// Slow work looks at the clock between documents, messages or pages, but
/// one parser may not (a complex PDF inside an archive): if the main thread
/// has not answered a little after the budget, what the slow reader left
/// (see `crate::save_partial`: an archive's names, say) is the answer, and
/// the process ends before the caller's timeout would kill it with nothing.
/// Without such text, the main thread answers or the caller gives up.
fn answer_late(budget: Duration, partial: crate::Partial) {
    let _ = std::thread::Builder::new().name("late answer".into()).spawn(move || {
        // the budget is 3/4 of the caller's timeout: half of the rest
        std::thread::sleep(budget + budget / 6);
        let answering = ANSWERING.lock().unwrap_or_else(|e| e.into_inner());
        if *answering {
            return;
        }
        let Some(e) = partial.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        write_text(&e);
        // with the lock still held: the main thread writes nothing after this
        std::process::exit(0);
    });
}

/// A model file for the worker: by its path, or (`--given`) as a handle
/// the caller opened and put into this process, its value first on stdin
/// (the restricted worker cannot open ProgramData\whereti itself).
enum Model {
    Path(PathBuf),
    Handle(usize),
}

impl Model {
    fn new(path: &str, given: bool) -> Model {
        if !given {
            return Model::Path(PathBuf::from(path));
        }
        let mut h = [0u8; 8];
        match std::io::stdin().lock().read_exact(&mut h) {
            Ok(()) => Model::Handle(u64::from_le_bytes(h) as usize),
            Err(_) => Model::Handle(0),
        }
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        use std::io::Seek;
        use std::os::windows::io::FromRawHandle;
        match self {
            Model::Path(p) => std::fs::read(p).map_err(|e| format!("cannot read {}: {e}", p.display())),
            Model::Handle(0) => Err("no model was given".into()),
            Model::Handle(h) => {
                // SAFETY: the caller put a file handle opened for reading into
                // this process; it stays open (ManuallyDrop) for another read.
                let mut file = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_handle(*h as std::os::windows::io::RawHandle) });
                let mut buf = Vec::new();
                file.seek(std::io::SeekFrom::Start(0)).and_then(|_| file.read_to_end(&mut buf)).map_err(|e| format!("cannot read the model: {e}"))?;
                Ok(buf)
            }
        }
    }
}

/// Worker side of `TagWorker`: photos in, tags out, until a zero length.
/// Request: u32 little-endian length, then the photo's bytes. Answer: one
/// line, `ok<TAB>label:share,label:share` or `err<TAB>message`. The model is
/// loaded on the first photo, once the process is inside its job.
fn serve_tags(model: Model) -> i32 {
    let dll = std::env::current_exe().map(|e| e.with_file_name("onnxruntime.dll")).unwrap_or_default();
    let mut tagger: Option<crate::tags::Tagger> = None;
    // a model that cannot load is not loaded again for every photo
    let mut failed: Option<String> = None;
    let (mut input, mut out) = (std::io::stdin().lock(), std::io::stdout().lock());
    loop {
        let mut len = [0u8; 4];
        if input.read_exact(&mut len).is_err() {
            return 0;
        }
        let len = u32::from_le_bytes(len) as usize;
        if len == 0 {
            return 0;
        }
        let mut bytes = vec![0u8; len];
        if input.read_exact(&mut bytes).is_err() {
            return EXIT_DAMAGED;
        }
        let answer = whereti_guard::guarded(|| {
            if let Some(e) = &failed {
                return Err(e.clone());
            }
            if tagger.is_none() {
                match model.bytes().and_then(|m| crate::tags::Tagger::from_bytes(&dll, &m)) {
                    Ok(t) => tagger = Some(t),
                    Err(e) => {
                        failed = Some(e.clone());
                        return Err(e);
                    }
                }
            }
            tagger.as_mut().map_or(Err("no model".to_string()), |t| t.tags(&bytes))
        })
        .unwrap_or_else(|| Err("the model failed".into()));
        let line = match answer {
            Ok(tags) => format!("ok\t{}\n", tags.iter().map(|(i, s)| format!("{i}:{s:.3}")).collect::<Vec<_>>().join(",")),
            Err(e) => format!("err\t{}\n", e.replace(['\n', '\r', '\t'], " ")),
        };
        if out.write_all(line.as_bytes()).and_then(|_| out.flush()).is_err() {
            return 0;
        }
    }
}

/// Worker side of `Sandbox::extract_file` for a mailbox: the file comes
/// as a handle the service opened read-only and let this process inherit.
fn serve_mailbox(handle: usize, max: usize) -> i32 {
    use std::os::windows::io::FromRawHandle;
    // SAFETY: the service duplicated a valid file handle, opened for reading, into this process
    let file = unsafe { std::fs::File::from_raw_handle(handle as std::os::windows::io::RawHandle) };
    let result = whereti_guard::guarded(|| {
        let mut out = crate::Out::new(max);
        crate::mailbox::mailbox(|| file.try_clone(), &mut out).map(|_| out.finish())
    })
    .unwrap_or_else(|| Err(ExtractError::Damaged("the mailbox reader failed".into())));
    answer(result)
}

/// Worker side of `EmbedWorker`: texts in, vectors out, until a zero
/// length. Request: u32 little-endian length, then UTF-8 text. Answer: one
/// line, `ok<TAB>` and the 384 signed bytes in hex, or `err<TAB>message`.
fn serve_embed(model: Model, tokenizer: Model) -> i32 {
    let dll = std::env::current_exe().map(|e| e.with_file_name("onnxruntime.dll")).unwrap_or_default();
    let mut embedder: Option<crate::meaning::Embedder> = None;
    // a model that cannot load is not loaded again for every text
    let mut failed: Option<String> = None;
    let (mut input, mut out) = (std::io::stdin().lock(), std::io::stdout().lock());
    loop {
        let mut len = [0u8; 4];
        if input.read_exact(&mut len).is_err() {
            return 0;
        }
        let len = u32::from_le_bytes(len) as usize;
        if len == 0 {
            return 0;
        }
        let mut bytes = vec![0u8; len];
        if input.read_exact(&mut bytes).is_err() {
            return EXIT_DAMAGED;
        }
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let answer = whereti_guard::guarded(|| {
            if let Some(e) = &failed {
                return Err(e.clone());
            }
            if embedder.is_none() {
                let loaded = model
                    .bytes()
                    .and_then(|m| Ok((m, tokenizer.bytes()?)))
                    .and_then(|(m, t)| crate::meaning::Embedder::from_bytes(&dll, &m, &t));
                match loaded {
                    Ok(e) => embedder = Some(e),
                    Err(e) => {
                        failed = Some(e.clone());
                        return Err(e);
                    }
                }
            }
            embedder.as_mut().map_or(Err("no model".to_string()), |e| e.embed(&text))
        })
        .unwrap_or_else(|| Err("the model failed".into()));
        let line = match answer {
            Ok(v) => format!("ok\t{}\n", crate::meaning::quantize(&v).iter().map(|b| format!("{:02x}", *b as u8)).collect::<String>()),
            Err(e) => format!("err\t{}\n", e.replace(['\n', '\r', '\t'], " ")),
        };
        if out.write_all(line.as_bytes()).and_then(|_| out.flush()).is_err() {
            return 0;
        }
    }
}

#[derive(Debug)]
pub enum SandboxError {
    Extract(ExtractError),
    /// The file is larger than the caller allows.
    TooLarge(u64),
    /// Could not read the file (locked, gone, no access).
    Io(std::io::Error),
    /// The worker ran out of time or memory, or crashed.
    Failed(String),
}

impl std::fmt::Display for SandboxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SandboxError::Extract(e) => e.fmt(f),
            SandboxError::TooLarge(n) => write!(f, "file too large ({} MB)", n >> 20),
            SandboxError::Io(e) => write!(f, "cannot read the file: {e}"),
            SandboxError::Failed(e) => write!(f, "{e}"),
        }
    }
}

/// Broker side: runs whereti-extract.exe with limits.
pub struct Sandbox {
    exe: PathBuf,
    pub timeout: Duration,
    pub memory_limit: usize,
    pub max_file: u64,
    /// OCR languages to try first (BCP-47, "ro-RO"), e.g. those of the user
    /// who asked; else the system's, else any Windows has.
    pub ocr_languages: Vec<String>,
}

impl Sandbox {
    /// The worker next to the running executable.
    pub fn beside_current_exe() -> Option<Sandbox> {
        let exe = std::env::current_exe().ok()?.with_file_name("whereti-extract.exe");
        exe.is_file().then(|| Sandbox::new(exe))
    }

    pub fn new(exe: PathBuf) -> Sandbox {
        Sandbox { exe, timeout: Duration::from_secs(10), memory_limit: 512 << 20, max_file: 100 << 20, ocr_languages: Vec::new() }
    }

    /// The worker runs with the restricted token (see `spawn`). `false`
    /// only where Windows' OCR, picture or PDF code failed with it and
    /// works without it: then the worker has its own lockdown alone. Waits
    /// for the check of the worker (extracting never does).
    pub fn restricted(&self) -> bool {
        sandbox_check(&self.exe, true).0
    }

    /// One line for the log: whether the worker has the restricted token,
    /// and what Windows' OCR, picture and PDF code can do in it. Waits for
    /// the check of the worker.
    pub fn sandbox_report(&self) -> String {
        sandbox_check(&self.exe, true).1
    }

    /// Reads `path` (sharing it with writers, so open files work) and
    /// extracts its text in the worker.
    pub fn extract_file(&self, path: &Path, max_chars: usize) -> Result<Extracted, SandboxError> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
        match crate::kind_of(&ext) {
            None => return Err(SandboxError::Extract(ExtractError::Unsupported)),
            // a mailbox can be gigabytes: the worker reads the open file itself
            Some(crate::Kind::Mailbox) => return self.extract_mailbox(path, max_chars),
            _ => {}
        }
        let bytes = read_shared(path, self.max_file)?;
        self.extract_bytes(&ext, bytes, max_chars)
    }

    /// A mailbox: opened here read-only, sharing it with any writer (while
    /// Outlook has it open, Windows refuses the open: it is tried again
    /// later). Its handle is duplicated into the worker alone, once the
    /// worker is in its job; at most 60 s, so Outlook started meanwhile
    /// waits little.
    fn extract_mailbox(&self, path: &Path, max_chars: usize) -> Result<Extracted, SandboxError> {
        use std::os::windows::io::AsRawHandle;
        let file = open_real(path).map_err(SandboxError::Io)?;
        let worker = Sandbox { exe: self.exe.clone(), timeout: Duration::from_secs(60), memory_limit: self.memory_limit, max_file: self.max_file, ocr_languages: Vec::new() };
        let result =
            worker.run_with(&["--mailbox".to_string(), "--max".to_string(), max_chars.to_string()], Vec::new(), Some(file.as_raw_handle()), max_chars);
        drop(file);
        result
    }

    pub fn extract_bytes(&self, ext: &str, bytes: Vec<u8>, max_chars: usize) -> Result<Extracted, SandboxError> {
        let mut args = vec!["--ext".to_string(), ext.to_string(), "--max".to_string(), max_chars.to_string()];
        if !self.ocr_languages.is_empty() {
            args.extend(["--ocr-lang".to_string(), self.ocr_languages.join(",")]);
        }
        self.run_with(&args, bytes, None, max_chars)
    }

    /// For the tests: the worker's exit code with `args` (a `--probe-...`).
    #[doc(hidden)]
    pub fn probe_exit(&self, args: &[&str]) -> Option<i32> {
        let job = Job::new(self.memory_limit).ok()?;
        let args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
        let (mut child, _) = crate::spawn::spawn(&self.exe, &args, restricted_works(&self.exe), false, &job, &[]).ok()?;
        drop(child.stdin.take());
        if !child.wait_for(self.timeout) {
            child.kill();
            return None;
        }
        child.exit_code()
    }

    /// Runs the worker with `args`, `bytes` on its stdin, inside the job.
    /// `give`: a handle duplicated into the worker (and only into it) once
    /// it is in its job, its value sent first on stdin. `max_chars`: the
    /// text it was asked for at most, which bounds what is read back.
    fn run_with(
        &self,
        args: &[String],
        bytes: Vec<u8>,
        give: Option<std::os::windows::io::RawHandle>,
        max_chars: usize,
    ) -> Result<Extracted, SandboxError> {
        // The worker stops its slow work (OCR, the documents in an archive)
        // a quarter before the timeout, so what it read gets back in time.
        let budget = (self.timeout.as_millis() as u64 * 3 / 4).to_string();
        let mut args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
        args.extend([std::ffi::OsStr::new("--budget"), std::ffi::OsStr::new(&budget)]);

        let job = Job::new(self.memory_limit).map_err(|e| SandboxError::Failed(format!("job object: {e}")))?;
        let give: Vec<_> = give.into_iter().collect();
        let (mut child, given) = crate::spawn::spawn(&self.exe, &args, restricted_works(&self.exe), true, &job, &give)
            .map_err(|e| SandboxError::Failed(format!("cannot start the extractor: {e}")))?;
        // the handle's value in the worker comes first
        let mut bytes = bytes;
        if let Some(h) = given.first() {
            let mut first = h.to_le_bytes().to_vec();
            first.extend_from_slice(&bytes);
            bytes = first;
        }

        let mut stdin = child.stdin.take().expect("piped");
        let writer = PipeThread::start(move || {
            let _ = stdin.write_all(&bytes);
        });
        let stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");
        let child = std::sync::Arc::new(child);
        // `T` or `F`, then at most 4 bytes a character, and some room: a
        // worker that sends more (a document took it over) is stopped
        let cap = max_chars.saturating_mul(4).saturating_add(64 << 10);
        let killer = child.clone();
        let reader = PipeThread::start(move || {
            let (out, over) = read_capped(stdout, cap);
            if over {
                killer.kill();
            }
            (out, over)
        });
        // an error message: its head is enough, the rest is read and dropped
        let err_reader = PipeThread::start(move || String::from_utf8_lossy(&read_head(stderr, ERR_CAP)).into_owned());

        let finished = child.wait_for(self.timeout);
        if !finished {
            child.kill();
        }
        let code = child.exit_code();
        // its pipes close with it (the job ends anything it could have left)
        drop(job);
        writer.finish();
        let (out, over) = reader.finish();
        let err = err_reader.finish();
        if over {
            return Err(SandboxError::Extract(ExtractError::Damaged(format!("the extractor sent more than {} KB of text", cap >> 10))));
        }
        if !finished {
            return Err(SandboxError::Failed(format!("took longer than {:.1} s", self.timeout.as_secs_f32())));
        }
        match code {
            Some(0) if !out.is_empty() => Ok(Extracted {
                truncated: out[0] == b'T',
                text: String::from_utf8_lossy(&out[1..]).into_owned(),
            }),
            Some(EXIT_UNSUPPORTED) => Err(SandboxError::Extract(ExtractError::Unsupported)),
            Some(EXIT_PROTECTED) => Err(SandboxError::Extract(ExtractError::Protected)),
            Some(EXIT_DAMAGED) => Err(SandboxError::Extract(ExtractError::Damaged(err))),
            code => Err(SandboxError::Failed(format!(
                "the extractor stopped (code {}){}",
                code.map_or("?".into(), |c| format!("{c:#x}")),
                if out.is_empty() && err.contains("memory") { " - out of memory" } else { "" }
            ))),
        }
    }
}

/// For the tests: restricted workers get a window station and desktop of
/// their own, as in the service, even when run as a user.
#[doc(hidden)]
pub fn use_own_desktop() {
    crate::spawn::OWN_DESKTOP.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Whether the worker `exe` does its work with the restricted token, found
/// once per worker: it is started with it and without it, and asked what
/// Windows' OCR, picture and PDF code can do (`--probe-sandbox`). Without
/// the restricted token only if it can do less with it. Never waits for
/// the check: until it is done, the restricted token (see `sandbox_check`).
fn restricted_works(exe: &Path) -> bool {
    sandbox_check(exe, false).0
}

/// Where the check of one worker stands.
enum Check {
    /// Being probed; meanwhile the last verdict, or the restricted token.
    Running { meanwhile: bool },
    /// Found; `again`: when to probe again (the probe failed or got no
    /// answer, which says nothing for good about the restricted token).
    Done { ok: bool, report: String, again: Option<std::time::Instant> },
}

static CHECKS: std::sync::Mutex<Vec<(PathBuf, Check)>> = std::sync::Mutex::new(Vec::new());
static CHECKED: std::sync::Condvar = std::sync::Condvar::new();

/// How long a probe that failed stands before the worker is probed again.
const PROBE_AGAIN: Duration = Duration::from_secs(600);
/// The same for one that could do less with the restricted token.
const PROBE_LESS_AGAIN: Duration = Duration::from_secs(6 * 3600);

/// `restricted_works`, and what was found, for the log. `wait`: for the
/// check (else, while it runs, what is used meanwhile). Nobody waits for
/// another caller's lock while a worker is probed: the probe runs unlocked,
/// in this thread when it waits, else in a thread of its own.
fn sandbox_check(exe: &Path, wait: bool) -> (bool, String) {
    let being_checked = |meanwhile: bool| (meanwhile, format!("restricted token: {}, being checked", if meanwhile { "yes" } else { "no" }));
    let mut checks = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
    let meanwhile = loop {
        let Some(i) = checks.iter().position(|(p, _)| p == exe) else {
            checks.push((exe.to_path_buf(), Check::Running { meanwhile: true }));
            break true;
        };
        match &checks[i].1 {
            Check::Done { ok, report, again } if again.is_none_or(|at| std::time::Instant::now() < at) => return (*ok, report.clone()),
            Check::Done { ok, .. } => {
                let meanwhile = *ok;
                checks[i].1 = Check::Running { meanwhile };
                break meanwhile;
            }
            Check::Running { meanwhile } if !wait => return being_checked(*meanwhile),
            Check::Running { .. } => checks = CHECKED.wait(checks).unwrap_or_else(|e| e.into_inner()),
        }
    };
    drop(checks);
    if wait {
        return probe_and_keep(exe, meanwhile);
    }
    let owned = exe.to_path_buf();
    match std::thread::Builder::new().name("whereti sandbox check".into()).spawn(move || drop(probe_and_keep(&owned, meanwhile))) {
        Ok(_) => being_checked(meanwhile),
        Err(_) => probe_and_keep(exe, meanwhile),
    }
}

/// Probes the worker and keeps the verdict for `sandbox_check`, waking
/// those who wait for it.
fn probe_and_keep(exe: &Path, meanwhile: bool) -> (bool, String) {
    let (ok, report, again) = whereti_guard::guarded(|| probe_sandbox(exe))
        .unwrap_or_else(|| (meanwhile, "restricted token: the check failed".into(), Some(std::time::Instant::now() + PROBE_AGAIN)));
    let mut checks = CHECKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, check)) = checks.iter_mut().find(|(p, _)| p == exe) {
        *check = Check::Done { ok, report: report.clone(), again };
    }
    CHECKED.notify_all();
    (ok, report)
}

/// Probes the worker `exe` (see `restricted_works`): whether to use the
/// restricted token, the line for the log, and when to probe again.
fn probe_sandbox(exe: &Path) -> (bool, String, Option<std::time::Instant>) {
    // what the worker answers, or why it did not (`true`: no answer in time)
    let probe = |restricted: bool| -> Result<String, (String, bool)> {
        let job = Job::new(512 << 20).map_err(|e| (format!("job object: {e}"), false))?;
        let (mut child, _) = crate::spawn::spawn(exe, &[std::ffi::OsStr::new("--probe-sandbox")], restricted, false, &job, &[])
            .map_err(|e| (e.to_string(), false))?;
        drop(child.stdin.take());
        let stdout = child.stdout.take().ok_or(("no stdout".to_string(), false))?;
        // one short line: its head is enough, the rest is read and dropped
        let reader = PipeThread::start(move || String::from_utf8_lossy(&read_head(stdout, ERR_CAP)).into_owned());
        let finished = child.wait_for(Duration::from_secs(20));
        if !finished {
            child.kill();
        }
        let code = child.exit_code();
        drop(job);
        let out = reader.finish();
        match (finished, code) {
            (true, Some(0)) => Ok(out),
            (false, _) => Err(("no answer in 20 s".into(), true)),
            (_, code) => Err((format!("stopped with code {:#x}", code.unwrap_or(-1)), false)),
        }
    };
    let can = |answer: &str| -> Vec<String> { answer.split_whitespace().filter(|w| w.ends_with("=1")).map(String::from).collect() };
    // one failure may be the moment's (an antivirus looking at the program,
    // memory short): asked twice before anything is decided
    let with = probe(true).or_else(|e| if e.1 { Err(e) } else { probe(true) });
    let again = |after: Duration| Some(std::time::Instant::now() + after);
    match with {
        // a busy machine (a boot): no verdict, the restricted token until the next probe
        Err((e, true)) => (true, format!("restricted token: yes, not checked ({e}; checked again later)"), again(PROBE_AGAIN)),
        // given up only for a worker that does run without it
        Err((e, _)) => match probe(false) {
            Ok(_) => (false, format!("restricted token: no ({e}; checked again later)"), again(PROBE_AGAIN)),
            Err((other, _)) => (true, format!("restricted token: yes ({e}; without it: {other}; checked again later)"), again(PROBE_AGAIN)),
        },
        Ok(with) if can(&with).len() >= 3 => (true, format!("restricted token: yes ({with})"), None),
        Ok(with) => match probe(false) {
            // less with it than without: until Windows can do it with it too
            Ok(without) if !can(&without).iter().all(|w| can(&with).contains(w)) => {
                (false, format!("restricted token: no ({with}; without it: {without}; checked again later)"), again(PROBE_LESS_AGAIN))
            }
            _ => (true, format!("restricted token: yes ({with})"), None),
        },
    }
}

/// A thread reading or writing one of a worker's pipes. Once the worker
/// has ended, its pipe ends close with it, but a process another thread
/// started meanwhile may hold copies for as long as it runs (see `spawn`):
/// then the read or write is cancelled after a short wait, and what was
/// read is kept.
struct PipeThread<T> {
    thread: std::thread::JoinHandle<()>,
    result: std::sync::mpsc::Receiver<T>,
}

impl<T: Send + Default + 'static> PipeThread<T> {
    fn start(f: impl FnOnce() -> T + Send + 'static) -> PipeThread<T> {
        let (tx, result) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        PipeThread { thread, result }
    }

    /// Its result, once the worker has ended.
    fn finish(self) -> T {
        use std::os::windows::io::AsRawHandle;
        use std::sync::mpsc::RecvTimeoutError;
        let mut wait = Duration::from_secs(2);
        loop {
            match self.result.recv_timeout(wait) {
                Ok(v) => return v,
                Err(RecvTimeoutError::Disconnected) => return T::default(),
                Err(RecvTimeoutError::Timeout) => {
                    // SAFETY: the handle of a thread we started, still held.
                    unsafe { windows_sys::Win32::System::IO::CancelSynchronousIo(self.thread.as_raw_handle() as _) };
                    wait = Duration::from_millis(50);
                }
            }
        }
    }

    /// Its result, if it comes within `timeout`; else `None`, and the
    /// thread is left to end once its pipe closes (kill the worker first).
    fn within(&self, timeout: Duration) -> Option<T> {
        self.result.recv_timeout(timeout).ok()
    }
}

/// What is kept of a worker's error messages (and of the probe's answer).
const ERR_CAP: usize = 4 << 10;
/// The longest line a model's worker answers: a text's vector takes under
/// 1 KB, a photo's tags less; an error message may be longer.
const LINE_CAP: usize = 256 << 10;

/// At most `cap` bytes from `r`; `true` when it had more (the rest is not
/// read). What a worker sends is read through this: a worker that a
/// document took over could otherwise fill the service's memory.
fn read_capped(r: impl Read, cap: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    let _ = r.take(cap as u64 + 1).read_to_end(&mut out);
    let over = out.len() > cap;
    out.truncate(cap);
    (out, over)
}

/// The first `cap` bytes from `r`; the rest is read and dropped, so the
/// worker is not held up writing it.
fn read_head(mut r: impl Read, cap: usize) -> Vec<u8> {
    let (head, over) = read_capped(&mut r, cap);
    if over {
        let _ = std::io::copy(&mut r, &mut std::io::sink());
    }
    head
}

/// One line of at most `cap` bytes, without its line end; `None` at the
/// end. A longer line is an error, and nothing more should be read.
fn line_within(r: &mut impl std::io::BufRead, cap: usize) -> std::io::Result<Option<String>> {
    use std::io::BufRead;
    let mut line = Vec::new();
    if r.take(cap as u64 + 1).read_until(b'\n', &mut line)? == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    } else if line.len() > cap {
        return Err(std::io::Error::new(std::io::ErrorKind::FileTooLarge, format!("a line longer than {} KB", cap >> 10)));
    }
    String::from_utf8(line).map(Some).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

// Broker side of the photo tags: one worker process that keeps the model
/// loaded and takes photos one by one (loading 84 MB per photo would cost
/// more than tagging it). Same limits as `Sandbox`: a Job Object with the
/// memory cap, below-normal priority, no window; a photo that takes longer
/// than the timeout kills the worker, and the next photo starts a new one.
pub struct TagWorker {
    exe: PathBuf,
    /// The worker's mode: `--tags <model>`, `--embed <model> --tokenizer <file>`.
    args: Vec<std::ffi::OsString>,
    /// The model files, opened here and handed to the worker in that order
    /// (`--given`): with its restricted token it cannot open them itself.
    files: Vec<PathBuf>,
    memory_limit: usize,
    pub timeout: Duration,
    running: Option<RunningTagger>,
}

/// What `TagWorker` answers for a file of no bytes, without asking.
const EMPTY: &str = "empty file";

/// The text model's worker (search by meaning): the same process kind as
/// `TagWorker`, in its `--embed` mode.
pub struct EmbedWorker(TagWorker);

impl EmbedWorker {
    /// The worker next to the running executable, with the model and its
    /// tokenizer; `None` when something is missing.
    pub fn beside_current_exe(model: &Path, tokenizer: &Path) -> Option<EmbedWorker> {
        let exe = std::env::current_exe().ok()?.with_file_name("whereti-extract.exe");
        let dll = exe.with_file_name("onnxruntime.dll");
        (exe.is_file() && dll.is_file() && model.is_file() && tokenizer.is_file()).then(|| EmbedWorker::with_exe(exe, model, tokenizer))
    }

    /// A given worker executable (tests); onnxruntime.dll must be beside it.
    pub fn with_exe(exe: PathBuf, model: &Path, tokenizer: &Path) -> EmbedWorker {
        EmbedWorker(TagWorker {
            exe,
            args: vec!["--embed".into(), model.into(), "--tokenizer".into(), tokenizer.into(), "--given".into()],
            files: vec![model.to_path_buf(), tokenizer.to_path_buf()],
            memory_limit: 768 << 20,
            timeout: Duration::from_secs(20),
            running: None,
        })
    }

    /// The vector of one text ("query: …" or "passage: …"), 384 signed bytes.
    pub fn embed(&mut self, text: &str) -> Result<Vec<i8>, String> {
        let hex = self.0.ask(text.as_bytes())?;
        let v: Vec<i8> = (0..hex.len() / 2)
            .filter_map(|i| u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok().map(|b| b as i8))
            .collect();
        if v.len() == crate::meaning::DIMS {
            Ok(v)
        } else {
            Err("bad vector".into())
        }
    }
}

struct RunningTagger {
    _job: Job,
    child: crate::spawn::Child,
    stdin: std::fs::File,
    /// Its answers, a line each; an error ends them (a line too long).
    lines: std::sync::mpsc::Receiver<Result<String, String>>,
}

impl Drop for RunningTagger {
    fn drop(&mut self) {
        // killed without a word: a worker that stopped reading would hold
        // up a write to its stdin
        self.child.kill();
        let _ = self.child.wait_for(Duration::from_secs(5));
    }
}

impl TagWorker {
    /// The worker next to the running executable, with `model`; `None` when
    /// the worker or ONNX Runtime is missing.
    pub fn beside_current_exe(model: &Path) -> Option<TagWorker> {
        let exe = std::env::current_exe().ok()?.with_file_name("whereti-extract.exe");
        let dll = exe.with_file_name("onnxruntime.dll");
        (exe.is_file() && dll.is_file() && model.is_file()).then(|| TagWorker::with_exe(exe, model))
    }

    /// A given worker executable (tests); onnxruntime.dll must be beside it.
    pub fn with_exe(exe: PathBuf, model: &Path) -> TagWorker {
        TagWorker {
            exe,
            args: vec!["--tags".into(), model.into(), "--given".into()],
            files: vec![model.to_path_buf()],
            memory_limit: 768 << 20,
            timeout: Duration::from_secs(20),
            running: None,
        }
    }

    fn start(&self) -> Result<RunningTagger, String> {
        use std::os::windows::io::AsRawHandle;
        let job = Job::new(self.memory_limit).map_err(|e| format!("job object: {e}"))?;
        let files: Vec<std::fs::File> =
            self.files.iter().map(|f| std::fs::File::open(f).map_err(|e| format!("cannot open {}: {e}", f.display()))).collect::<Result<_, _>>()?;
        let handles: Vec<_> = files.iter().map(|f| f.as_raw_handle()).collect();
        let args: Vec<&std::ffi::OsStr> = self.args.iter().map(|a| a.as_os_str()).collect();
        let (mut child, given) = crate::spawn::spawn(&self.exe, &args, restricted_works(&self.exe), false, &job, &handles)
            .map_err(|e| format!("cannot start the extractor: {e}"))?;
        drop(files);
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        // the model files' handles first; it waits for the first request
        // before loading anything
        let first: Vec<u8> = given.iter().flat_map(|h| h.to_le_bytes()).collect();
        if let Err(e) = stdin.write_all(&first) {
            child.kill();
            return Err(format!("the tagger stopped: {e}"));
        }
        // a few answers ahead at most: a worker that sends more waits
        let (tx, lines) = std::sync::mpsc::sync_channel(2);
        std::thread::spawn(move || {
            let mut stdout = std::io::BufReader::new(stdout);
            loop {
                let line = match line_within(&mut stdout, LINE_CAP) {
                    Ok(Some(line)) => Ok(line),
                    Err(e) if e.kind() == std::io::ErrorKind::FileTooLarge => Err(format!("the worker sent {e}")),
                    _ => return,
                };
                let end = line.is_err();
                if tx.send(line).is_err() || end {
                    return;
                }
            }
        });
        Ok(RunningTagger { _job: job, child, stdin, lines })
    }

    /// The tags of one photo: `(label, share)`, best first.
    pub fn tags(&mut self, bytes: &[u8]) -> Result<Vec<(usize, f32)>, String> {
        // the photo's trouble, not the model's
        if bytes.is_empty() {
            return Err(format!("{}: {EMPTY}", crate::tags::UNDECODABLE));
        }
        let list = self.ask(bytes)?;
        Ok(list
            .split(',')
            .filter_map(|t| {
                let (i, s) = t.split_once(':')?;
                Some((i.parse().ok()?, s.parse().ok()?))
            })
            .collect())
    }

    /// One request; the answer after `ok<TAB>`. Nothing is empty: a zero
    /// length tells the worker to stop.
    fn ask(&mut self, bytes: &[u8]) -> Result<String, String> {
        if bytes.is_empty() {
            return Err(EMPTY.into());
        }
        if self.running.is_none() {
            self.running = Some(self.start()?);
        }
        let run = self.running.as_mut().expect("started");
        // written by a thread of its own: a worker that stops reading its
        // stdin without ending would hold this one up for good
        let mut stdin = match run.stdin.try_clone() {
            Ok(s) => s,
            Err(e) => {
                self.running = None;
                return Err(format!("the tagger stopped: {e}"));
            }
        };
        let mut request = Vec::with_capacity(4 + bytes.len());
        request.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        request.extend_from_slice(bytes);
        let writer = PipeThread::start(move || Some(stdin.write_all(&request).and_then(|_| stdin.flush()).map_err(|e| e.to_string())));
        let sent = writer.within(self.timeout);
        if !matches!(sent, Some(Some(Ok(())))) {
            // killed first, so the write ends too
            run.child.kill();
            writer.finish();
            self.running = None;
            return Err(match sent {
                Some(Some(Err(e))) => format!("the tagger stopped: {e}"),
                _ => format!("the tagger took no request in {} s", self.timeout.as_secs()),
            });
        }
        let line = match run.lines.recv_timeout(self.timeout) {
            Ok(Ok(line)) => line,
            Ok(Err(e)) => {
                // what else it sends is no answer to anything
                self.running = None;
                return Err(e);
            }
            Err(_) => {
                // too slow, out of memory or crashed: a new one next time
                self.running = None;
                return Err(format!("no answer in {} s", self.timeout.as_secs()));
            }
        };
        match line.split_once('\t') {
            Some(("ok", answer)) => Ok(answer.to_string()),
            Some(("err", e)) => Err(e.to_string()),
            _ => Err(format!("unexpected answer: {line}")),
        }
    }
}

/// Opens `path` to read, sharing it with its writers, only if the file
/// opened is the one at `path` itself. The service reads as SYSTEM files a
/// user asked about (and checked to be readable by that user); a folder on
/// the way swapped for a junction would otherwise send it to someone
/// else's file. Read from the handle this returns, never by path again.
pub fn open_real(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_SHARE_ALL: u32 = 0x1 | 0x2 | 0x4;
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
    // a link is not even followed: it could lead the service to a server of
    // someone's choosing (a folder on the way is checked below)
    if std::fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, format!("{} is a link: not read", path.display())));
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_SEQUENTIAL_SCAN)
        .open(path)?;
    let real = final_path(&file)?;
    if !same_path(&real, path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("{} leads to {} (a link on the way): not read", path.display(), real.display()),
        ));
    }
    Ok(file)
}

/// Where an open file really is, as a DOS path.
fn final_path(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{GetFinalPathNameByHandleW, FILE_NAME_NORMALIZED, VOLUME_NAME_DOS};
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: an open handle and a buffer of the given length.
        let n = unsafe {
            GetFinalPathNameByHandleW(file.as_raw_handle() as _, buf.as_mut_ptr(), buf.len() as u32, FILE_NAME_NORMALIZED | VOLUME_NAME_DOS)
        } as usize;
        if n == 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n < buf.len() {
            let s = String::from_utf16_lossy(&buf[..n]);
            let s = match s.strip_prefix(r"\\?\UNC\") {
                Some(rest) => format!(r"\\{rest}"),
                None => s.strip_prefix(r"\\?\").unwrap_or(&s).to_string(),
            };
            return Ok(PathBuf::from(s));
        }
        buf.resize(n + 1, 0);
    }
}

/// The same path, letter case, slashes and short 8.3 names aside (`real` is
/// what Windows reports for an open file; `asked` may use short names, a
/// `\\?\` prefix, or a SUBST or network drive letter).
fn same_path(real: &Path, asked: &Path) -> bool {
    let norm = |p: &Path| p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let asked = dos_target(asked);
    norm(real) == norm(&asked) || norm(real) == norm(&long_path(&asked))
}

/// `path` as Windows names an open file: no `\\?\` prefix, and a drive
/// letter made by SUBST or for a network share replaced by the folder or
/// share it stands for. Drive letters are the system's (or, in the app,
/// the user's own), which no other user can change: no race here.
fn dos_target(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    let s = match s.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => s.strip_prefix(r"\\?\").unwrap_or(&s).to_string(),
    };
    let b = s.as_bytes();
    if b.len() < 2 || b[1] != b':' || !b[0].is_ascii_alphabetic() {
        return PathBuf::from(s);
    }
    let drive = s[..2].to_ascii_uppercase();
    match dos_device(&drive).and_then(|target| drive_target(&drive, &target)) {
        Some(m) => PathBuf::from(format!("{m}{}", &s[2..])),
        None => PathBuf::from(s),
    }
}

/// The folder or share the drive letter `drive` (`X:`) stands for, from
/// what Windows says it is (`target`); `None` for a drive of its own.
fn drive_target(drive: &str, target: &str) -> Option<String> {
    if let Some(dir) = target.strip_prefix(r"\??\") {
        // SUBST: \??\C:\some\folder, or onto a share: \??\UNC\server\share
        let dir = dir.trim_end_matches('\\');
        return Some(match dir.get(..4).filter(|p| p.eq_ignore_ascii_case(r"UNC\")) {
            Some(_) => format!(r"\\{}", &dir[4..]),
            None => dir.to_string(),
        });
    }
    // a network drive: \Device\LanmanRedirector\;Z:0000000000012345\server\share
    let upper = target.to_ascii_uppercase();
    upper.find(&format!(";{drive}")).and_then(|at| target[at + 1..].find('\\').map(|p| format!(r"\{}", &target[at + 1 + p..])))
}

/// What a DOS device name (`X:`) stands for.
fn dos_device(name: &str) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let mut buf = vec![0u16; 1024];
    // SAFETY: a NUL-terminated name and a buffer of the given length.
    let n = unsafe { QueryDosDeviceW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 {
        return None;
    }
    // a list of NUL-terminated names: the first is the current one
    let first = buf[..n].split(|&c| c == 0).next()?;
    Some(String::from_utf16_lossy(first))
}

/// `path` with its short 8.3 names spelled out (`RUNNER~1` -> `runneradmin`).
/// It names each folder as it is, links included, never where they lead.
fn long_path(path: &Path) -> PathBuf {
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut buf = vec![0u16; 512];
    loop {
        // SAFETY: a NUL-terminated path and a buffer of the given length.
        let n = unsafe { GetLongPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
        if n == 0 {
            return path.to_path_buf();
        }
        if n < buf.len() {
            return PathBuf::from(String::from_utf16_lossy(&buf[..n]));
        }
        buf.resize(n + 1, 0);
    }
}

/// Reads a file without blocking its writers and without changing its
/// last-access time (only at its real path, see `open_real`).
pub fn read_shared(path: &Path, max: u64) -> Result<Vec<u8>, SandboxError> {
    let file = open_real(path).map_err(SandboxError::Io)?;
    let len = file.metadata().map_err(SandboxError::Io)?.len();
    if len > max {
        return Err(SandboxError::TooLarge(len));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(max).read_to_end(&mut bytes).map_err(SandboxError::Io)?;
    Ok(bytes)
}

/// A Job Object that caps memory and kills its processes when dropped.
pub(crate) struct Job(windows_sys::Win32::Foundation::HANDLE);

// SAFETY: a kernel handle may be used and closed from any thread.
unsafe impl Send for Job {}

impl Job {
    pub(crate) fn new(memory_limit: usize) -> std::io::Result<Job> {
        use windows_sys::Win32::System::JobObjects::*;
        unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let job = Job(h);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_PROCESS_MEMORY
                | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
                | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
            info.BasicLimitInformation.ActiveProcessLimit = 1;
            info.ProcessMemoryLimit = memory_limit;
            let ok = SetInformationJobObject(
                h,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            // nothing of the user's session: not the clipboard, not other
            // programs' windows, no other desktop, no shutting down
            let ui = JOBOBJECT_BASIC_UI_RESTRICTIONS {
                UIRestrictionsClass: JOB_OBJECT_UILIMIT_READCLIPBOARD
                    | JOB_OBJECT_UILIMIT_WRITECLIPBOARD
                    | JOB_OBJECT_UILIMIT_HANDLES
                    | JOB_OBJECT_UILIMIT_GLOBALATOMS
                    | JOB_OBJECT_UILIMIT_DESKTOP
                    | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
                    | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                    | JOB_OBJECT_UILIMIT_EXITWINDOWS,
            };
            let ok = SetInformationJobObject(
                h,
                JobObjectBasicUIRestrictions,
                &ui as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            );
            if ok == 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(job)
        }
    }

    pub(crate) fn assign(&self, process: std::os::windows::io::RawHandle) -> std::io::Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        if unsafe { AssignProcessToJobObject(self.0, process as _) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn drive_letters_map_to_what_they_stand_for() {
        assert_eq!(drive_target("X:", r"\??\C:\Users\ana\acte\").as_deref(), Some(r"C:\Users\ana\acte"));
        // SUBST onto a share names it as an open file is named
        assert_eq!(drive_target("X:", r"\??\UNC\server\share\acte").as_deref(), Some(r"\\server\share\acte"));
        assert_eq!(drive_target("Z:", r"\Device\LanmanRedirector\;Z:0000000000012345\server\share").as_deref(), Some(r"\\server\share"));
        assert_eq!(drive_target("C:", r"\Device\HarddiskVolume3"), None);
    }

    #[test]
    fn a_pipe_held_elsewhere_is_not_waited_for() {
        use std::os::windows::io::FromRawHandle;
        let (mut r, mut w) = (std::ptr::null_mut(), std::ptr::null_mut());
        // SAFETY: two out-pointers, no attributes.
        assert_ne!(unsafe { windows_sys::Win32::System::Pipes::CreatePipe(&mut r, &mut w, std::ptr::null(), 0) }, 0);
        // SAFETY: fresh handles, owned from here.
        let (mut read, mut write) = unsafe { (std::fs::File::from_raw_handle(r as _), std::fs::File::from_raw_handle(w as _)) };
        write.write_all(b"partial").unwrap();
        // the write end stays open, as in a process that inherited it
        let t = Instant::now();
        let reader = PipeThread::start(move || {
            let mut out = Vec::new();
            let _ = read.read_to_end(&mut out);
            out
        });
        assert_eq!(reader.finish(), b"partial");
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
        drop(write);
    }

    #[test]
    fn what_a_worker_sends_is_read_up_to_a_cap() {
        use std::io::Cursor;
        assert_eq!(read_capped(Cursor::new(b"Fabc"), 4), (b"Fabc".to_vec(), false));
        assert_eq!(read_capped(Cursor::new(b"Fabcd"), 4), (b"Fabc".to_vec(), true));
        // the rest of an error message is read, not kept
        let mut long = Cursor::new(vec![b'x'; 10_000]);
        assert_eq!(read_head(&mut long, 100).len(), 100);
        assert_eq!(long.position(), 10_000);

        let mut lines = Cursor::new(b"ok\t1:0.5\r\nerr\tno\nlast".to_vec());
        assert_eq!(line_within(&mut lines, 16).unwrap().as_deref(), Some("ok\t1:0.5"));
        assert_eq!(line_within(&mut lines, 16).unwrap().as_deref(), Some("err\tno"));
        assert_eq!(line_within(&mut lines, 16).unwrap().as_deref(), Some("last"));
        assert!(line_within(&mut lines, 16).unwrap().is_none());
        // exactly the cap fits, one byte more does not
        let mut lines = Cursor::new(b"abcd\nabcde\n".to_vec());
        assert_eq!(line_within(&mut lines, 4).unwrap().as_deref(), Some("abcd"));
        assert_eq!(line_within(&mut lines, 4).unwrap_err().kind(), std::io::ErrorKind::FileTooLarge);
    }

    #[test]
    fn an_empty_file_is_not_sent_to_the_model() {
        // a zero length would stop the worker: refused before it starts
        let missing = std::env::temp_dir().join(format!("whereti-no-model-{}", std::process::id()));
        let mut tagger = TagWorker::with_exe(missing.with_extension("exe"), &missing);
        let e = tagger.tags(&[]).unwrap_err();
        assert!(e.starts_with(crate::tags::UNDECODABLE) && e.ends_with("empty file"), "{e}");
        assert!(tagger.running.is_none());
        let mut embedder = EmbedWorker::with_exe(missing.with_extension("exe"), &missing, &missing);
        assert_eq!(embedder.embed("").unwrap_err(), "empty file");
    }

    #[test]
    fn a_failed_check_does_not_hold_callers_and_is_tried_again() {
        let missing = std::env::temp_dir().join(format!("whereti-no-worker-{}.exe", std::process::id()));
        // the first caller does not wait for the probe: the restricted token meanwhile
        let t = Instant::now();
        let (ok, report) = sandbox_check(&missing, false);
        assert!(ok && report.contains("being checked"), "{report}");
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
        // the worker cannot start, with the restricted token or without it:
        // no reason to do without it
        let (ok, report) = sandbox_check(&missing, true);
        assert!(ok && report.contains("checked again later"), "{report}");
        assert_eq!(sandbox_check(&missing, false), (ok, report));
        // once that while is over, probed again, the last verdict meanwhile
        {
            let mut checks = CHECKS.lock().unwrap();
            let (_, check) = checks.iter_mut().find(|(p, _)| *p == missing).unwrap();
            let Check::Done { ok, again, .. } = check else { panic!("not done") };
            (*ok, *again) = (false, Some(Instant::now()));
        }
        let (ok, report) = sandbox_check(&missing, false);
        assert!(!ok && report.contains("being checked"), "{report}");
        assert!(sandbox_check(&missing, true).0);
    }
}
