//! Ephemeral in-process session server owned by `cargo unkernel test | bench | nextest`.
//!
//! Keeps a warm restored Linux VM (and decoded `RamSnapshot` + `unkernel-rs` in-process `.cwasm`
//! cache) alive for the duration of a single Cargo invocation so multi-binary test suites pay
//! the kernel/snapshot load cost only once instead of once per test binary.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use unkernel_rs::{ExecOptions, MountSpec, RamSnapshot, Vm, VmConfig, default_cache_dir};

use crate::cli::SessionIsolation;
use crate::kwtty_client::{StdinEvent, run_exec_streaming};
use crate::paths::{MountPlan, safe_mirror_guest_path};
use crate::snapshot::{SnapshotOptions, load_or_create_base_snapshot};

pub const SESSION_ADDR_ENV: &str = "CARGO_UNKERNEL_SESSION_ADDR";
pub const SESSION_TOKEN_ENV: &str = "CARGO_UNKERNEL_SESSION_TOKEN";
pub const SESSION_VERSION_ENV: &str = "CARGO_UNKERNEL_SESSION_VERSION";

const PROTOCOL_VERSION: u32 = 1;
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

// Wire frame tags
const TAG_HELLO: u8 = 1;
const TAG_STDIN: u8 = 2;
const TAG_STDIN_EOF: u8 = 3;
const TAG_SIGNAL: u8 = 4;
const TAG_STDOUT: u8 = 5;
const TAG_STDERR: u8 = 6;
const TAG_EXIT: u8 = 7;
const TAG_ERROR: u8 = 8;

#[derive(Debug, Serialize, Deserialize)]
struct HelloRequest {
    version: u32,
    token: String,
    distro: String,
    program: String,
    args: Vec<String>,
    cwd: String,
    user: Option<String>,
    env: BTreeMap<String, String>,
    timeout_ms: Option<u64>,
    /// Any additional read-only host directories required (e.g., doctest temp binary dir).
    extra_ro_mounts: Vec<(PathBuf, String)>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ExitResponse {
    code: i32,
    exec_ms: u64,
    mode: String,
}

fn write_frame<W: Write>(w: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut hdr = [0u8; 5];
    hdr[0] = tag;
    hdr[1..5].copy_from_slice(&len.to_le_bytes());
    w.write_all(&hdr)?;
    if !payload.is_empty() {
        w.write_all(payload)?;
    }
    w.flush()
}

fn read_frame<R: Read>(r: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut hdr = [0u8; 5];
    match r.read_exact(&mut hdr) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let tag = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("session frame exceeds limit ({len} bytes)"),
        ));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)?;
    }
    Ok(Some((tag, payload)))
}

fn generate_token_hex() -> Result<String> {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 32];
    rng.fill(&mut bytes)
        .map_err(|_| anyhow!("failed to generate CSPRNG session token"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(unix)]
mod transport {
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};

    pub struct Listener {
        inner: UnixListener,
        sock_dir: PathBuf,
        addr: String,
    }

    pub type Stream = UnixStream;

    pub fn bind(cache_root: &Path) -> Result<Listener> {
        let base_dir = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| cache_root.to_path_buf())
            .join("cargo-unkernel")
            .join(format!(
                "sess-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
        fs::create_dir_all(&base_dir)
            .with_context(|| format!("create session dir {}", base_dir.display()))?;
        let _ = fs::set_permissions(&base_dir, fs::Permissions::from_mode(0o700));
        let sock_path = base_dir.join("session.sock");
        let inner = UnixListener::bind(&sock_path)
            .with_context(|| format!("bind session socket {}", sock_path.display()))?;
        let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600));
        inner.set_nonblocking(true)?;
        Ok(Listener {
            inner,
            sock_dir: base_dir,
            addr: sock_path.to_string_lossy().into_owned(),
        })
    }

    impl Listener {
        pub fn addr(&self) -> &str {
            &self.addr
        }

        pub fn accept(&self) -> io::Result<Stream> {
            let (stream, _) = self.inner.accept()?;
            stream.set_nonblocking(false)?;
            Ok(stream)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.sock_dir);
        }
    }

    pub fn connect(addr: &str) -> io::Result<Stream> {
        UnixStream::connect(addr)
    }
}

#[cfg(not(unix))]
mod transport {
    use std::io;
    use std::net::{TcpListener, TcpStream};
    use std::path::Path;

    use anyhow::{Context, Result};

    pub struct Listener {
        inner: TcpListener,
        addr: String,
    }

    pub type Stream = TcpStream;

    pub fn bind(_cache_root: &Path) -> Result<Listener> {
        let inner = TcpListener::bind("127.0.0.1:0").context("bind loopback session listener")?;
        let addr = inner.local_addr()?.to_string();
        inner.set_nonblocking(true)?;
        Ok(Listener { inner, addr })
    }

    impl Listener {
        pub fn addr(&self) -> &str {
            &self.addr
        }

        pub fn accept(&self) -> io::Result<Stream> {
            let (stream, _) = self.inner.accept()?;
            stream.set_nonblocking(false)?;
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
    }

    pub fn connect(addr: &str) -> io::Result<Stream> {
        let s = TcpStream::connect(addr)?;
        let _ = s.set_nodelay(true);
        Ok(s)
    }
}

struct SessionState {
    token: String,
    distro: String,
    isolation: SessionIsolation,
    base_snapshot: RamSnapshot,
    /// Shared long-lived VM when `isolation == SessionIsolation::Session`.
    shared_vm: Mutex<Option<SharedVm>>,
}

struct SharedVm {
    vm: Vm,
    mounted_guests: HashSet<String>,
}

impl SharedVm {
    fn shutdown(self) {
        self.vm.pause();
        self.vm.shutdown();
    }
}

/// Handle to a running in-process session server. Dropping shuts down the listener and VMs.
pub struct SessionServerHandle {
    pub addr: String,
    pub token: String,
    pub version: String,
    stop: Arc<AtomicBool>,
    state: Arc<SessionState>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SessionServerHandle {
    /// Start an ephemeral session server with pre-restored VM (or in-memory snapshot for
    /// `--isolation binary`) and initial workspace/target mounts.
    pub fn start(
        base_cfg: VmConfig,
        isolation: SessionIsolation,
        snap_opts: SnapshotOptions,
    ) -> Result<Self> {
        let distro_name = base_cfg
            .distro
            .clone()
            .unwrap_or_else(|| "none".to_string());
        let cache_root = base_cfg.cache_dir.clone().unwrap_or_else(default_cache_dir);

        let (base_snapshot, _snap_path, _hit) = load_or_create_base_snapshot(&base_cfg, snap_opts)?;

        let initial_shared = if isolation == SessionIsolation::Session {
            let vm = base_snapshot
                .restore(None, None)
                .map_err(|e| anyhow!("failed to restore session VM: {e:#}"))?;
            let mounted_guests: HashSet<String> = base_cfg
                .mounts
                .iter()
                .map(|m| m.guest_path.trim_end_matches('/').to_string())
                .collect();
            Some(SharedVm { vm, mounted_guests })
        } else {
            None
        };

        let token = generate_token_hex()?;
        let listener = transport::bind(&cache_root)?;
        let addr = listener.addr().to_string();
        let stop = Arc::new(AtomicBool::new(false));

        let state = Arc::new(SessionState {
            token: token.clone(),
            distro: distro_name,
            isolation,
            base_snapshot,
            shared_vm: Mutex::new(initial_shared),
        });

        let stop_bg = Arc::clone(&stop);
        let state_bg = Arc::clone(&state);

        let thread = std::thread::Builder::new()
            .name("cargo-unkernel-session".into())
            .spawn(move || {
                while !stop_bg.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok(stream) => {
                            let st = Arc::clone(&state_bg);
                            let _ = std::thread::Builder::new()
                                .name("cargo-unkernel-session-conn".into())
                                .spawn(move || {
                                    handle_connection(stream, &st);
                                });
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                drop(listener);
            })
            .context("spawn session server thread")?;

        Ok(Self {
            addr,
            token,
            version: env!("CARGO_PKG_VERSION").to_string(),
            stop,
            state,
            thread: Some(thread),
        })
    }

    pub fn shutdown(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if let Ok(mut guard) = self.state.shared_vm.lock()
            && let Some(shared) = guard.take()
        {
            shared.shutdown();
        }
    }
}

impl Drop for SessionServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn handle_connection(mut stream: transport::Stream, state: &SessionState) {
    let mut reader = match stream.try_clone() {
        Ok(r) => r,
        Err(_) => return,
    };

    let hello_payload = match read_frame(&mut reader) {
        Ok(Some((TAG_HELLO, bytes))) => bytes,
        _ => return,
    };
    let req: HelloRequest = match serde_json::from_slice(&hello_payload) {
        Ok(r) => r,
        Err(e) => {
            let _ = write_frame(&mut stream, TAG_ERROR, format!("bad HELLO: {e}").as_bytes());
            return;
        }
    };
    if req.version != PROTOCOL_VERSION
        || !constant_time_eq(req.token.as_bytes(), state.token.as_bytes())
    {
        let _ = write_frame(&mut stream, TAG_ERROR, b"unauthorized or protocol mismatch");
        return;
    }
    if req.distro != state.distro {
        let _ = write_frame(
            &mut stream,
            TAG_ERROR,
            format!(
                "distro mismatch (session={}, requested={})",
                state.distro, req.distro
            )
            .as_bytes(),
        );
        return;
    }

    let (stdin_tx, stdin_rx) = mpsc::channel::<StdinEvent>();
    let _rx_thread = std::thread::Builder::new()
        .name("cargo-unkernel-session-rx".into())
        .spawn(move || {
            while let Ok(Some((tag, payload))) = read_frame(&mut reader) {
                match tag {
                    TAG_STDIN => {
                        if stdin_tx.send(StdinEvent::Data(payload)).is_err() {
                            break;
                        }
                    }
                    TAG_STDIN_EOF => {
                        let _ = stdin_tx.send(StdinEvent::Eof);
                        break;
                    }
                    TAG_SIGNAL => {
                        let sig = String::from_utf8_lossy(&payload).into_owned();
                        let _ = stdin_tx.send(StdinEvent::Signal(sig));
                    }
                    _ => {}
                }
            }
            let _ = stdin_tx.send(StdinEvent::Eof);
        });

    let mut exec_opts = ExecOptions::new(&req.program, req.args.iter().map(String::as_str));
    exec_opts.cwd = Some(req.cwd.clone());
    exec_opts.user = req.user.clone();
    exec_opts.env = req.env.clone();
    exec_opts.timeout_ms = None;

    let exec_timeout = req.timeout_ms.map(Duration::from_millis);
    let writer = Arc::new(Mutex::new(stream));
    let t0 = Instant::now();

    let run_result: Result<(i32, &'static str)> = match state.isolation {
        SessionIsolation::Session => {
            // Attach any on-demand read-only mounts (e.g. doctest temp directories) under lock,
            // then run the binary on the shared session VM.
            let mut guard = state.shared_vm.lock().unwrap();
            if guard.is_none() {
                match state.base_snapshot.restore(None, None) {
                    Ok(vm) => {
                        *guard = Some(SharedVm {
                            vm,
                            mounted_guests: HashSet::new(),
                        });
                    }
                    Err(e) => {
                        let _ = write_frame(
                            &mut *writer.lock().unwrap(),
                            TAG_ERROR,
                            format!("session VM restore failed: {e:#}").as_bytes(),
                        );
                        return;
                    }
                }
            }
            let shared = guard.as_mut().unwrap();
            let mut mount_err = None;
            for (host_dir, guest_dir) in &req.extra_ro_mounts {
                let norm = guest_dir.trim_end_matches('/').to_string();
                if !shared.mounted_guests.contains(&norm) && host_dir.is_dir() {
                    if let Err(e) = shared.vm.mount(host_dir, guest_dir, true) {
                        mount_err = Some(anyhow!(
                            "failed to attach ro mount {}->{}: {e:#}",
                            host_dir.display(),
                            guest_dir
                        ));
                        break;
                    }
                    shared.mounted_guests.insert(norm);
                }
            }
            if let Some(err) = mount_err {
                Err(err)
            } else {
                let w_out = Arc::clone(&writer);
                let w_err = Arc::clone(&writer);
                run_exec_streaming(
                    &shared.vm,
                    &exec_opts,
                    stdin_rx,
                    exec_timeout,
                    move |chunk| {
                        write_frame(&mut *w_out.lock().unwrap(), TAG_STDOUT, chunk)
                            .context("write session stdout")
                    },
                    move |chunk| {
                        write_frame(&mut *w_err.lock().unwrap(), TAG_STDERR, chunk)
                            .context("write session stderr")
                    },
                )
                .map(|code| (code, "session-shared"))
            }
        }
        SessionIsolation::Binary => {
            // Fresh pristine VM restored from the in-memory RamSnapshot (0 ms disk/cwasm).
            match state.base_snapshot.restore(None, None) {
                Ok(vm) => {
                    let mut setup_err = None;
                    for (host_dir, guest_dir) in &req.extra_ro_mounts {
                        if host_dir.is_dir()
                            && let Err(e) = vm.mount(host_dir, guest_dir, true)
                        {
                            setup_err = Some(anyhow!("attach ro mount failed: {e:#}"));
                            break;
                        }
                    }
                    let res = if let Some(err) = setup_err {
                        Err(err)
                    } else {
                        let w_out = Arc::clone(&writer);
                        let w_err = Arc::clone(&writer);
                        run_exec_streaming(
                            &vm,
                            &exec_opts,
                            stdin_rx,
                            exec_timeout,
                            move |chunk| {
                                write_frame(&mut *w_out.lock().unwrap(), TAG_STDOUT, chunk)
                                    .context("write session stdout")
                            },
                            move |chunk| {
                                write_frame(&mut *w_err.lock().unwrap(), TAG_STDERR, chunk)
                                    .context("write session stderr")
                            },
                        )
                        .map(|code| (code, "session-isolated"))
                    };
                    // Reap VM on a background thread so client exit isn't delayed.
                    let _ = std::thread::Builder::new()
                        .name("cargo-unkernel-reaper".into())
                        .spawn(move || {
                            vm.pause();
                            vm.shutdown();
                        });
                    res
                }
                Err(e) => Err(anyhow!("in-memory snapshot restore failed: {e:#}")),
            }
        }
    };

    let exec_ms = t0.elapsed().as_millis() as u64;
    let mut guard = writer.lock().unwrap();
    match run_result {
        Ok((code, mode)) => {
            let resp = ExitResponse {
                code,
                exec_ms,
                mode: mode.to_string(),
            };
            if let Ok(bytes) = serde_json::to_vec(&resp) {
                let _ = write_frame(&mut *guard, TAG_EXIT, &bytes);
            }
        }
        Err(err) => {
            let _ = write_frame(&mut *guard, TAG_ERROR, format!("{err:#}").as_bytes());
        }
    }
}

/// Parameters for forwarding an execution to an active session server.
pub struct SessionClientRequest<'a> {
    pub distro: &'a str,
    pub mount_plan: &'a MountPlan,
    pub program: &'a str,
    pub args: &'a [String],
    pub cwd: &'a str,
    pub user: Option<&'a str>,
    pub env: &'a BTreeMap<String, String>,
    pub timeout_ms: Option<u64>,
    pub verbose: bool,
}

/// Attempt to execute via an active parent session server (`CARGO_UNKERNEL_SESSION_ADDR`).
///
/// Returns `Ok(Some(exit_code))` if handled by the session server, or `Ok(None)` if no
/// compatible session server is active (caller should fall back to standalone boot).
pub fn try_run_via_session(req: &SessionClientRequest<'_>) -> Result<Option<i32>> {
    let Ok(addr) = std::env::var(SESSION_ADDR_ENV) else {
        return Ok(None);
    };
    let Ok(token) = std::env::var(SESSION_TOKEN_ENV) else {
        return Ok(None);
    };
    if let Ok(ver) = std::env::var(SESSION_VERSION_ENV)
        && ver != env!("CARGO_PKG_VERSION")
    {
        return Ok(None);
    }

    let mut stream = match transport::connect(&addr) {
        Ok(s) => s,
        Err(e) => {
            if req.verbose {
                eprintln!(
                    "[cargo-unkernel] session connect failed ({e}); falling back to standalone"
                );
            }
            return Ok(None);
        }
    };

    let extra_ro_mounts: Vec<(PathBuf, String)> = req
        .mount_plan
        .mounts
        .iter()
        .filter(|m| m.read_only && !m.copy_on_write)
        .map(|m| (m.host_path.clone(), m.guest_path.clone()))
        .collect();

    let hello = HelloRequest {
        version: PROTOCOL_VERSION,
        token,
        distro: req.distro.to_string(),
        program: req.program.to_string(),
        args: req.args.to_vec(),
        cwd: req.cwd.to_string(),
        user: req.user.map(str::to_string),
        env: req.env.clone(),
        timeout_ms: req.timeout_ms,
        extra_ro_mounts,
    };
    let hello_bytes = serde_json::to_vec(&hello)?;
    if write_frame(&mut stream, TAG_HELLO, &hello_bytes).is_err() {
        return Ok(None);
    }

    // Spawn host stdin forwarder to session server.
    if let Ok(mut tx_stream) = stream.try_clone() {
        let _ = std::thread::Builder::new()
            .name("cargo-unkernel-client-stdin".into())
            .spawn(move || {
                let mut stdin = io::stdin().lock();
                let mut buf = [0u8; 4096];
                while let Ok(n) = stdin.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    if write_frame(&mut tx_stream, TAG_STDIN, &buf[..n]).is_err() {
                        return;
                    }
                }
                let _ = write_frame(&mut tx_stream, TAG_STDIN_EOF, &[]);
            });
    }

    let mut received_any_output = false;
    loop {
        match read_frame(&mut stream) {
            Ok(Some((TAG_STDOUT, payload))) => {
                received_any_output = true;
                let mut out = io::stdout().lock();
                let _ = out.write_all(&payload);
                let _ = out.flush();
            }
            Ok(Some((TAG_STDERR, payload))) => {
                received_any_output = true;
                let mut err = io::stderr().lock();
                let _ = err.write_all(&payload);
                let _ = err.flush();
            }
            Ok(Some((TAG_EXIT, payload))) => {
                let resp: ExitResponse =
                    serde_json::from_slice(&payload).context("decode session EXIT response")?;
                if req.verbose {
                    eprintln!(
                        "[cargo-unkernel] session=hit ({}) exec={}ms exit={}",
                        resp.mode, resp.exec_ms, resp.code
                    );
                }
                return Ok(Some(resp.code));
            }
            Ok(Some((TAG_ERROR, payload))) => {
                let msg = String::from_utf8_lossy(&payload).into_owned();
                if !received_any_output && msg.contains("distro mismatch") {
                    if req.verbose {
                        eprintln!("[cargo-unkernel] session {msg}; falling back to standalone");
                    }
                    return Ok(None);
                }
                bail!("session server error: {msg}");
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                if !received_any_output {
                    return Ok(None);
                }
                bail!("session server closed connection before EXIT");
            }
            Err(e) => {
                if !received_any_output {
                    return Ok(None);
                }
                return Err(e).context("read from session server");
            }
        }
    }
}

/// Build the base mounts for a session server from workspace root and target dir.
pub fn build_session_mounts(
    workspace_root: &Path,
    target_dir: &Path,
    target_triple: &str,
    workspace_mode: crate::cli::MountMode,
    extra_mounts: &[MountSpec],
    mirror_host_paths: bool,
) -> Vec<MountSpec> {
    let mut mounts = Vec::new();
    let ws_guest = if mirror_host_paths {
        safe_mirror_guest_path(workspace_root).unwrap_or_else(|| "/workspace".to_string())
    } else {
        "/workspace".to_string()
    };
    mounts.push(MountSpec {
        host_path: workspace_root.to_path_buf(),
        guest_path: ws_guest,
        read_only: workspace_mode == crate::cli::MountMode::Ro,
        copy_on_write: workspace_mode == crate::cli::MountMode::Cow,
    });

    if !target_dir.starts_with(workspace_root) && target_dir.is_dir() {
        // Pre-create `<target_dir>/<triple>/tmp` BEFORE mounting `<target_dir>` read-only so
        // the mountpoint directory exists on the host and can be overlaid writable in the guest.
        let tmp_dir = target_dir.join(target_triple).join("tmp");
        let _ = std::fs::create_dir_all(&tmp_dir);

        let tgt_guest = if mirror_host_paths {
            safe_mirror_guest_path(target_dir).unwrap_or_else(|| "/run/cargo-unkernel/bin".into())
        } else {
            "/run/cargo-unkernel/bin".into()
        };
        mounts.push(MountSpec {
            host_path: target_dir.to_path_buf(),
            guest_path: tgt_guest,
            read_only: true,
            copy_on_write: false,
        });
        if tmp_dir.is_dir() {
            let tmp_guest = if mirror_host_paths {
                safe_mirror_guest_path(&tmp_dir)
                    .unwrap_or_else(|| "/run/cargo-unkernel/tmpdir".into())
            } else {
                "/run/cargo-unkernel/tmpdir".into()
            };
            mounts.push(MountSpec {
                host_path: tmp_dir,
                guest_path: tmp_guest,
                read_only: false,
                copy_on_write: workspace_mode != crate::cli::MountMode::Rw,
            });
        }
    }

    mounts.extend(extra_mounts.iter().cloned());
    mounts
}
