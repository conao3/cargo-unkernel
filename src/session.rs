//! Ephemeral in-process session server owned by `cargo unkernel test | bench | nextest`.
//!
//! Keeps a warm restored Linux VM (and decoded `RamSnapshot` + `unkernel-rs` in-process `.cwasm`
//! cache) alive for the duration of a single Cargo invocation so multi-binary test suites pay
//! the kernel/snapshot load cost only once instead of once per test binary.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use unkernel_rs::{
    ExecOptions, MountSpec, RamSnapshot, RestoreOptions, Vm, VmConfig, default_cache_dir,
};

use crate::cli::{MountMode, SessionIsolation};
use crate::kwtty_client::{StdinEvent, run_exec_streaming};
use crate::paths::{MountPlan, canonicalize_best_effort, safe_mirror_guest_path};
use crate::snapshot::{SnapshotOptions, load_or_create_base_snapshot};

pub const SESSION_ADDR_ENV: &str = "CARGO_UNKERNEL_SESSION_ADDR";
pub const SESSION_TOKEN_ENV: &str = "CARGO_UNKERNEL_SESSION_TOKEN";
pub const SESSION_VERSION_ENV: &str = "CARGO_UNKERNEL_SESSION_VERSION";

const PROTOCOL_VERSION: u32 = 2;
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(5);
const STDIN_CHANNEL_BOUND: usize = 64;

// Wire frame tags
const TAG_HELLO: u8 = 1;
const TAG_STDIN: u8 = 2;
const TAG_STDIN_EOF: u8 = 3;
const TAG_SIGNAL: u8 = 4;
const TAG_STDOUT: u8 = 5;
const TAG_STDERR: u8 = 6;
const TAG_EXIT: u8 = 7;
const TAG_ERROR: u8 = 8;
/// Explicit server acknowledgement sent BEFORE execution begins (and before the client
/// spawns its stdin reader thread), preventing stdin loss or double-execution on fallback.
const TAG_READY: u8 = 9;
/// Explicit pre-execution decline (policy/mount mismatch): client falls back cleanly to standalone.
const TAG_FALLBACK: u8 = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct RequestedMount {
    host_path: PathBuf,
    guest_path: String,
    read_only: bool,
    copy_on_write: bool,
}

impl RequestedMount {
    fn from_spec(m: &MountSpec) -> Self {
        Self {
            host_path: canonicalize_best_effort(&m.host_path),
            guest_path: m.guest_path.trim_end_matches('/').to_string(),
            read_only: m.read_only,
            copy_on_write: m.copy_on_write,
        }
    }

    fn mode_key(&self) -> (bool, bool) {
        (self.read_only, self.copy_on_write)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct HelloRequest {
    version: u32,
    token: String,
    distro: String,
    mount_mode: String,
    memory_mib: u32,
    cpus: u32,
    distro_file: Option<PathBuf>,
    bundle_file: Option<PathBuf>,
    program: String,
    args: Vec<String>,
    cwd: String,
    user: Option<String>,
    env: BTreeMap<String, String>,
    timeout_ms: Option<u64>,
    requested_mounts: Vec<RequestedMount>,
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

fn generate_random_hex(len_bytes: usize) -> Result<String> {
    let rng = SystemRandom::new();
    let mut bytes = vec![0u8; len_bytes];
    rng.fill(&mut bytes)
        .map_err(|_| anyhow!("failed to generate CSPRNG random bytes"))?;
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
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result, anyhow, bail};

    use super::generate_random_hex;

    /// Conservative `sun_path` ceiling (macOS limit is 104 bytes including NUL).
    const MAX_UNIX_SOCK_PATH_BYTES: usize = 96;

    pub struct Listener {
        inner: UnixListener,
        sock_dir: PathBuf,
        addr: String,
    }

    pub type Stream = UnixStream;

    fn current_uid() -> u32 {
        unsafe extern "C" {
            fn geteuid() -> u32;
        }
        unsafe { geteuid() }
    }

    /// Socket directories to try in order, skipping those whose socket path would be too long.
    fn sock_dir_candidates(
        runtime_dir: Option<PathBuf>,
        cache_root: &Path,
        dir_name: &str,
    ) -> Vec<PathBuf> {
        [
            runtime_dir.filter(|dir| dir.is_absolute()),
            Some(cache_root.to_path_buf()),
            Some(PathBuf::from("/tmp")),
        ]
        .into_iter()
        .flatten()
        .map(|parent| parent.join(dir_name))
        .filter(|dir| dir.join("s.sock").as_os_str().len() <= MAX_UNIX_SOCK_PATH_BYTES)
        .collect()
    }

    pub fn bind(cache_root: &Path) -> Result<Listener> {
        bind_in(
            std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from),
            cache_root,
        )
    }

    /// Bind in the first usable directory. `XDG_RUNTIME_DIR` can name a missing directory or
    /// one owned by another user (for example under `su` or in a container).
    fn bind_in(runtime_dir: Option<PathBuf>, cache_root: &Path) -> Result<Listener> {
        let rand_suffix = generate_random_hex(4)?;
        let dir_name = format!("cu-{}-{rand_suffix}", std::process::id());
        let mut last_err = None;
        for sock_dir in sock_dir_candidates(runtime_dir, cache_root, &dir_name) {
            match bind_at(sock_dir) {
                Ok(listener) => return Ok(listener),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("no usable session socket directory")))
    }

    fn bind_at(sock_dir: PathBuf) -> Result<Listener> {
        fs::create_dir_all(&sock_dir)
            .with_context(|| format!("create session dir {}", sock_dir.display()))?;
        fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 session dir {}", sock_dir.display()))?;

        let meta = fs::symlink_metadata(&sock_dir)?;
        if !meta.file_type().is_dir() || meta.uid() != current_uid() || (meta.mode() & 0o077) != 0 {
            bail!(
                "session directory {} failed ownership/permission check",
                sock_dir.display()
            );
        }

        let sock_path = sock_dir.join("s.sock");
        let inner = UnixListener::bind(&sock_path)
            .with_context(|| format!("bind session socket {}", sock_path.display()))?;
        fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("chmod 0600 session socket {}", sock_path.display()))?;
        inner.set_nonblocking(true)?;
        Ok(Listener {
            inner,
            sock_dir,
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

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn unusable_runtime_dir_falls_back_to_the_cache_root() {
            let dir = tempfile::Builder::new()
                .prefix("cu")
                .tempdir_in("/tmp")
                .unwrap();
            let not_a_dir = dir.path().join("file");
            fs::write(&not_a_dir, b"").unwrap();
            let cache_root = dir.path().join("cache");

            let listener = bind_in(Some(not_a_dir), &cache_root).unwrap();
            assert!(Path::new(listener.addr()).starts_with(&cache_root));
            assert!(connect(listener.addr()).is_ok());
        }

        #[test]
        fn overlong_and_relative_socket_directories_are_skipped() {
            let long = PathBuf::from("/").join("x".repeat(MAX_UNIX_SOCK_PATH_BYTES));
            assert_eq!(
                sock_dir_candidates(Some("relative".into()), &long, "cu-1"),
                [PathBuf::from("/tmp/cu-1")]
            );
        }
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

struct SessionPolicy {
    distro: String,
    mount_mode: String,
    memory_mib: u32,
    cpus: u32,
    distro_file: Option<PathBuf>,
    bundle_file: Option<PathBuf>,
}

type MountEntry = (PathBuf, (bool, bool));
type MountTable = HashMap<String, MountEntry>;

/// Shared VM with its own mount table lock so `run_exec_streaming(&vm, ...)` runs
/// lock-free and concurrently across parallel `cargo nextest` test processes.
struct SharedVm {
    vm: Arc<Vm>,
    /// `guest_path` -> `(canonical_host_path, (read_only, copy_on_write))`
    mounted: Mutex<MountTable>,
}

impl SharedVm {
    fn from_vm(vm: Vm, initial_mounts: &[MountSpec]) -> Self {
        let mut map = HashMap::new();
        for m in initial_mounts {
            let rm = RequestedMount::from_spec(m);
            map.insert(rm.guest_path.clone(), (rm.host_path.clone(), rm.mode_key()));
        }
        Self {
            vm: Arc::new(vm),
            mounted: Mutex::new(map),
        }
    }
}

struct SessionState {
    token: String,
    policy: SessionPolicy,
    isolation: SessionIsolation,
    base_snapshot: RamSnapshot,
    initial_mounts: Vec<MountSpec>,
    /// Shared VM (`Arc` cloned out before exec so `stop_inner` is never blocked by running tests).
    shared_vm: Mutex<Option<Arc<SharedVm>>>,
    /// Active `--isolation binary` VMs tracked so `stop_inner` shuts them down promptly on exit.
    active_binary_vms: Mutex<Vec<Arc<Vm>>>,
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
        mount_mode: MountMode,
        isolation: SessionIsolation,
        snap_opts: SnapshotOptions,
    ) -> Result<Self> {
        let distro_name = base_cfg
            .distro
            .clone()
            .unwrap_or_else(|| "none".to_string());
        let cache_root = base_cfg.cache_dir.clone().unwrap_or_else(default_cache_dir);
        let initial_mounts = base_cfg.mounts.clone();

        let policy = SessionPolicy {
            distro: distro_name,
            mount_mode: mount_mode.as_str().to_string(),
            memory_mib: base_cfg.memory_mib,
            cpus: base_cfg.cpus,
            distro_file: base_cfg
                .distro_file
                .as_deref()
                .map(canonicalize_best_effort),
            bundle_file: base_cfg
                .bundle_file
                .as_deref()
                .map(canonicalize_best_effort),
        };

        let (base_snapshot, _snap_path, _hit) = load_or_create_base_snapshot(&base_cfg, snap_opts)?;

        let initial_shared = if isolation == SessionIsolation::Session {
            let vm = base_snapshot
                .restore_with_options(RestoreOptions::default())
                .map_err(|e| anyhow!("failed to restore session VM: {e:#}"))?;
            Some(Arc::new(SharedVm::from_vm(vm, &initial_mounts)))
        } else {
            None
        };

        let token = generate_random_hex(32)?;
        let listener = transport::bind(&cache_root)?;
        let addr = listener.addr().to_string();
        let stop = Arc::new(AtomicBool::new(false));

        let state = Arc::new(SessionState {
            token: token.clone(),
            policy,
            isolation,
            base_snapshot,
            initial_mounts,
            shared_vm: Mutex::new(initial_shared),
            active_binary_vms: Mutex::new(Vec::new()),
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
                        Err(_) => {
                            // Keep accept loop alive across transient errors (e.g. EMFILE/EINTR).
                            std::thread::sleep(Duration::from_millis(20));
                        }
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
        // Take the `Arc<SharedVm>` without waiting for any in-flight exec: `vm.pause(); vm.shutdown()`
        // immediately terminates any lingering guest processes and unblocks `read_frame`.
        if let Ok(mut guard) = self.state.shared_vm.lock()
            && let Some(shared) = guard.take()
        {
            shared.vm.pause();
            shared.vm.shutdown();
        }
        if let Ok(mut guard) = self.state.active_binary_vms.lock() {
            for vm in guard.drain(..) {
                vm.pause();
                vm.shutdown();
            }
        }
    }
}

impl Drop for SessionServerHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn check_policy_matches(policy: &SessionPolicy, req: &HelloRequest) -> Option<String> {
    if req.distro != policy.distro {
        return Some(format!(
            "distro mismatch (session={}, requested={})",
            policy.distro, req.distro
        ));
    }
    if req.mount_mode != policy.mount_mode {
        return Some(format!(
            "mount_mode mismatch (session={}, requested={})",
            policy.mount_mode, req.mount_mode
        ));
    }
    if req.memory_mib != policy.memory_mib || req.cpus != policy.cpus {
        return Some(format!(
            "resource mismatch (session={}MiB/{}cpu, requested={}MiB/{}cpu)",
            policy.memory_mib, policy.cpus, req.memory_mib, req.cpus
        ));
    }
    if req.distro_file != policy.distro_file || req.bundle_file != policy.bundle_file {
        return Some("custom distro_file/bundle_file mismatch".to_string());
    }
    None
}

/// Ensure every client-requested mount is satisfied identically on `vm` (attaching missing
/// `:ro` mounts on demand if no conflicting guest path is already mounted).
/// Returns `Ok(())` if satisfied, or `Err(reason)` if the client must fall back to standalone.
fn verify_and_attach_mounts(
    vm: &Vm,
    mounted: &mut MountTable,
    requested: &[RequestedMount],
) -> std::result::Result<(), String> {
    // First validate all requested mounts before mutating anything.
    let mut to_attach_ro: Vec<&RequestedMount> = Vec::new();
    for rm in requested {
        if let Some((existing_host, existing_mode)) = mounted.get(&rm.guest_path) {
            if existing_host != &rm.host_path || *existing_mode != rm.mode_key() {
                return Err(format!(
                    "mount conflict at {} (session={}, requested={})",
                    rm.guest_path,
                    existing_host.display(),
                    rm.host_path.display()
                ));
            }
        } else if rm.read_only && !rm.copy_on_write && rm.host_path.is_dir() {
            to_attach_ro.push(rm);
        } else {
            return Err(format!(
                "requested writable/missing mount {} -> {} is not pre-mounted in session",
                rm.host_path.display(),
                rm.guest_path
            ));
        }
    }

    for rm in to_attach_ro {
        vm.mount(&rm.host_path, &rm.guest_path, true)
            .map_err(|e| format!("failed to attach ro mount {}: {e:#}", rm.guest_path))?;
        mounted.insert(rm.guest_path.clone(), (rm.host_path.clone(), rm.mode_key()));
    }
    Ok(())
}

fn handle_connection(mut stream: transport::Stream, state: &SessionState) {
    // Bound pre-authentication read so idle local connections cannot park threads forever.
    let _ = stream.set_read_timeout(Some(PRE_AUTH_TIMEOUT));
    let mut reader = match stream.try_clone() {
        Ok(r) => r,
        Err(_) => return,
    };

    let hello_payload = match read_frame(&mut reader) {
        Ok(Some((TAG_HELLO, bytes))) => bytes,
        _ => return,
    };
    let _ = reader.set_read_timeout(None);
    let _ = stream.set_read_timeout(None);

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
    if let Some(reason) = check_policy_matches(&state.policy, &req) {
        let _ = write_frame(&mut stream, TAG_FALLBACK, reason.as_bytes());
        return;
    }

    // Prepare VM and verify/attach all requested mounts BEFORE sending `TAG_READY`.
    enum PreparedVm {
        Shared(Arc<Vm>),
        Isolated(Arc<Vm>),
    }

    let prepared = match state.isolation {
        SessionIsolation::Session => {
            let shared = {
                let mut guard = state.shared_vm.lock().unwrap();
                if guard.is_none() {
                    match state
                        .base_snapshot
                        .restore_with_options(RestoreOptions::default())
                    {
                        Ok(vm) => {
                            *guard = Some(Arc::new(SharedVm::from_vm(vm, &state.initial_mounts)));
                        }
                        Err(e) => {
                            let _ = write_frame(
                                &mut stream,
                                TAG_FALLBACK,
                                format!("session VM restore failed: {e:#}").as_bytes(),
                            );
                            return;
                        }
                    }
                }
                Arc::clone(guard.as_ref().unwrap())
            };

            let mount_check = {
                let mut mguard = shared.mounted.lock().unwrap();
                verify_and_attach_mounts(&shared.vm, &mut mguard, &req.requested_mounts)
            };
            if let Err(reason) = mount_check {
                let _ = write_frame(&mut stream, TAG_FALLBACK, reason.as_bytes());
                return;
            }
            PreparedVm::Shared(Arc::clone(&shared.vm))
        }
        SessionIsolation::Binary => {
            let vm = match state
                .base_snapshot
                .restore_with_options(RestoreOptions::default())
            {
                Ok(v) => Arc::new(v),
                Err(e) => {
                    let _ = write_frame(
                        &mut stream,
                        TAG_FALLBACK,
                        format!("in-memory snapshot restore failed: {e:#}").as_bytes(),
                    );
                    return;
                }
            };
            let mut mounted = HashMap::new();
            for m in &state.initial_mounts {
                let rm = RequestedMount::from_spec(m);
                mounted.insert(rm.guest_path.clone(), (rm.host_path.clone(), rm.mode_key()));
            }
            if let Err(reason) = verify_and_attach_mounts(&vm, &mut mounted, &req.requested_mounts)
            {
                vm.pause();
                vm.shutdown();
                let _ = write_frame(&mut stream, TAG_FALLBACK, reason.as_bytes());
                return;
            }
            state
                .active_binary_vms
                .lock()
                .unwrap()
                .push(Arc::clone(&vm));
            PreparedVm::Isolated(vm)
        }
    };

    // Acknowledge readiness so the client now knows execution is committed and starts forwarding stdin.
    if write_frame(&mut stream, TAG_READY, &[]).is_err() {
        if let PreparedVm::Isolated(vm) = prepared {
            reap_isolated_vm(state, vm);
        }
        return;
    }

    // Bounded stdin channel + disconnect detector: stays alive AFTER `TAG_STDIN_EOF` so an
    // unexpected client kill (SIGKILL/SIGTERM) sends `StdinEvent::Disconnect` -> kills guest!
    let (stdin_tx, stdin_rx) = mpsc::sync_channel::<StdinEvent>(STDIN_CHANNEL_BOUND);
    let exec_finished = Arc::new(AtomicBool::new(false));
    let rx_done = Arc::clone(&exec_finished);
    let _rx_thread = std::thread::Builder::new()
        .name("cargo-unkernel-session-rx".into())
        .spawn(move || {
            loop {
                match read_frame(&mut reader) {
                    Ok(Some((TAG_STDIN, payload))) => {
                        if stdin_tx.send(StdinEvent::Data(payload)).is_err() {
                            return;
                        }
                    }
                    Ok(Some((TAG_STDIN_EOF, _))) => {
                        if stdin_tx.send(StdinEvent::Eof).is_err() {
                            return;
                        }
                        // Do NOT break: keep waiting on socket to detect abrupt client disconnect!
                    }
                    Ok(Some((TAG_SIGNAL, payload))) => {
                        let sig = String::from_utf8_lossy(&payload).into_owned();
                        let _ = stdin_tx.send(StdinEvent::Signal(sig));
                    }
                    Ok(Some(_)) => {}
                    Ok(None) | Err(_) => {
                        if !rx_done.load(Ordering::Acquire) {
                            let _ = stdin_tx.send(StdinEvent::Disconnect);
                        }
                        return;
                    }
                }
            }
        });

    let mut exec_opts = ExecOptions::new(&req.program, req.args.iter().map(String::as_str));
    exec_opts.cwd = Some(req.cwd.clone());
    exec_opts.user = req.user.clone();
    exec_opts.env = req.env.clone();
    exec_opts.timeout_ms = None;

    let exec_timeout = req.timeout_ms.map(Duration::from_millis);
    let writer = Arc::new(Mutex::new(stream));
    let t0 = Instant::now();

    let (vm_ref, mode_label) = match &prepared {
        PreparedVm::Shared(vm) => (vm.as_ref(), "session-shared"),
        PreparedVm::Isolated(vm) => (vm.as_ref(), "session-isolated"),
    };

    let w_out = Arc::clone(&writer);
    let w_err = Arc::clone(&writer);
    let run_result = run_exec_streaming(
        vm_ref,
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
    );

    exec_finished.store(true, Ordering::Release);
    let exec_ms = t0.elapsed().as_millis() as u64;

    {
        let mut guard = writer.lock().unwrap();
        match run_result {
            Ok(code) => {
                let resp = ExitResponse {
                    code,
                    exec_ms,
                    mode: mode_label.to_string(),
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

    if let PreparedVm::Isolated(vm) = prepared {
        reap_isolated_vm(state, vm);
    }
}

fn reap_isolated_vm(state: &SessionState, vm: Arc<Vm>) {
    if let Ok(mut list) = state.active_binary_vms.lock() {
        list.retain(|entry| !Arc::ptr_eq(entry, &vm));
    }
    let _ = std::thread::Builder::new()
        .name("cargo-unkernel-reaper".into())
        .spawn(move || {
            vm.pause();
            vm.shutdown();
        });
}

/// Parameters for forwarding an execution to an active session server.
pub struct SessionClientRequest<'a> {
    pub distro: &'a str,
    pub mount_mode: MountMode,
    pub memory_mib: u32,
    pub cpus: u32,
    pub distro_file: Option<&'a Path>,
    pub bundle_file: Option<&'a Path>,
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
/// compatible session server accepted the request (stdin is untouched; caller falls back cleanly).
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

    let requested_mounts: Vec<RequestedMount> = req
        .mount_plan
        .mounts
        .iter()
        .map(RequestedMount::from_spec)
        .collect();

    let hello = HelloRequest {
        version: PROTOCOL_VERSION,
        token,
        distro: req.distro.to_string(),
        mount_mode: req.mount_mode.as_str().to_string(),
        memory_mib: req.memory_mib,
        cpus: req.cpus,
        distro_file: req.distro_file.map(canonicalize_best_effort),
        bundle_file: req.bundle_file.map(canonicalize_best_effort),
        program: req.program.to_string(),
        args: req.args.to_vec(),
        cwd: req.cwd.to_string(),
        user: req.user.map(str::to_string),
        env: req.env.clone(),
        timeout_ms: req.timeout_ms,
        requested_mounts,
    };
    let hello_bytes = serde_json::to_vec(&hello)?;
    if write_frame(&mut stream, TAG_HELLO, &hello_bytes).is_err() {
        return Ok(None);
    }

    // Wait for explicit `TAG_READY` BEFORE touching host stdin or committing to session execution!
    match read_frame(&mut stream) {
        Ok(Some((TAG_READY, _))) => {}
        Ok(Some((TAG_FALLBACK, payload))) => {
            if req.verbose {
                eprintln!(
                    "[cargo-unkernel] session declined ({}); falling back to standalone",
                    String::from_utf8_lossy(&payload)
                );
            }
            return Ok(None);
        }
        Ok(Some((TAG_ERROR, payload))) => {
            if req.verbose {
                eprintln!(
                    "[cargo-unkernel] session rejected ({}); falling back to standalone",
                    String::from_utf8_lossy(&payload)
                );
            }
            return Ok(None);
        }
        _ => return Ok(None),
    }

    // Committed to session execution: start host stdin forwarder now (never leaks on fallback).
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

    loop {
        match read_frame(&mut stream) {
            Ok(Some((TAG_STDOUT, payload))) => {
                let mut out = io::stdout().lock();
                let _ = out.write_all(&payload);
                let _ = out.flush();
            }
            Ok(Some((TAG_STDERR, payload))) => {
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
                if let Some(limit) = req.timeout_ms
                    && exceeded_timeout(&resp, limit)
                {
                    eprintln!("cargo-unkernel: guest process timed out after {limit} ms");
                }
                return Ok(Some(resp.code));
            }
            Ok(Some((TAG_ERROR, payload))) => {
                let msg = String::from_utf8_lossy(&payload).into_owned();
                bail!("session server error: {msg}");
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                bail!("session server closed connection before EXIT");
            }
            Err(e) => {
                return Err(e).context("read from session server");
            }
        }
    }
}

/// A guest process may itself exit with 124, so the elapsed time must also reach the limit.
fn exceeded_timeout(resp: &ExitResponse, limit_ms: u64) -> bool {
    resp.code == 124 && resp.exec_ms >= limit_ms
}

/// Build the base mounts for a session server from workspace root (both canonical and optional
/// logical symlink alias) and target dir, matching `paths::plan_mounts` semantics.
pub fn build_session_mounts(
    workspace_canon: &Path,
    workspace_logical: Option<&Path>,
    target_dir_canon: &Path,
    target_triple: &str,
    workspace_mode: MountMode,
    extra_mounts: &[MountSpec],
    mirror_host_paths: bool,
) -> Vec<MountSpec> {
    let mut mounts = Vec::new();
    let preferred_ws = workspace_logical.unwrap_or(workspace_canon);
    let ws_guest = if mirror_host_paths {
        safe_mirror_guest_path(preferred_ws).unwrap_or_else(|| "/workspace".to_string())
    } else {
        "/workspace".to_string()
    };
    mounts.push(MountSpec {
        host_path: workspace_canon.to_path_buf(),
        guest_path: ws_guest,
        read_only: workspace_mode == MountMode::Ro,
        copy_on_write: workspace_mode == MountMode::Cow,
    });

    let target_outside_ws = !target_dir_canon.starts_with(workspace_canon);
    if target_outside_ws {
        // Ensure fresh external `CARGO_TARGET_DIR` (and `<target>/<triple>/tmp`) exists when rw
        // so the session VM mounts both up front before `cargo test` compiles into it.
        let tmp_dir = target_dir_canon.join(target_triple).join("tmp");
        if workspace_mode == MountMode::Rw {
            let _ = std::fs::create_dir_all(&tmp_dir);
        }
        if target_dir_canon.is_dir() {
            let tgt_guest = if mirror_host_paths {
                safe_mirror_guest_path(target_dir_canon)
                    .unwrap_or_else(|| "/run/cargo-unkernel/bin".into())
            } else {
                "/run/cargo-unkernel/bin".into()
            };
            mounts.push(MountSpec {
                host_path: target_dir_canon.to_path_buf(),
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
                    copy_on_write: workspace_mode != MountMode::Rw,
                });
            }
        }
    } else if workspace_mode == MountMode::Ro {
        // In-workspace `--ro`: overlay `<target>/<triple>/tmp` as `:cow` if present so
        // `env!("CARGO_TARGET_TMPDIR")` stays writable without mutating host files.
        let tmp_dir = target_dir_canon.join(target_triple).join("tmp");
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
                copy_on_write: true,
            });
        }
    }

    mounts.extend(extra_mounts.iter().cloned());
    mounts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_is_distinguished_from_a_guest_exit_code_of_124() {
        let resp = |code, exec_ms| ExitResponse {
            code,
            exec_ms,
            mode: "session-shared".into(),
        };
        assert!(exceeded_timeout(&resp(124, 3000), 3000));
        assert!(!exceeded_timeout(&resp(124, 10), 3000));
        assert!(!exceeded_timeout(&resp(0, 3001), 3000));
    }

    #[test]
    fn frames_round_trip_and_oversized_frames_are_rejected() {
        let mut wire = Vec::new();
        write_frame(&mut wire, TAG_STDOUT, b"hello").unwrap();
        write_frame(&mut wire, TAG_STDIN_EOF, &[]).unwrap();
        let mut reader = wire.as_slice();
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some((TAG_STDOUT, b"hello".to_vec()))
        );
        assert_eq!(
            read_frame(&mut reader).unwrap(),
            Some((TAG_STDIN_EOF, Vec::new()))
        );
        assert_eq!(read_frame(&mut reader).unwrap(), None);

        let mut oversized = vec![TAG_HELLO];
        oversized.extend_from_slice(&(MAX_FRAME_BYTES as u32 + 1).to_le_bytes());
        assert!(read_frame(&mut oversized.as_slice()).is_err());
    }
}
