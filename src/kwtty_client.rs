//! Minimal `kwtty` binary-protocol client over `unkernel_rs::Vm::vsock_connect(TTY_PORT, ...)`.
//!
//! Unlike `Vm::run_stdio_pipes` (which hardcodes the host process's own stdin/stdout/stderr),
//! this client accepts arbitrary callbacks/channels for stdout, stderr, stdin, signal
//! forwarding, and clean disconnect-triggered cancellation (`KILL` + vsock reset).

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};
use unkernel_rs::kwtty::TTY_PORT;
use unkernel_rs::{ExecOptions, Vm, VsockStream};

const TTY_VERSION: u16 = 1;
const TTY_MAX_WRITE: usize = 4096;
const TTY_MAX_PAYLOAD: usize = 65535;
const OPENED_SIZE: usize = 14;

const FRAME_OPEN: u8 = 1;
const FRAME_DATA: u8 = 2;
const FRAME_EXIT: u8 = 4;
const FRAME_ERROR: u8 = 5;
const FRAME_SIGNAL: u8 = 6;
const FRAME_STDIN_EOF: u8 = 7;
const FRAME_STDERR: u8 = 8;

/// Input event sent from a runner client into a live `kwtty` guest process.
pub enum StdinEvent {
    Data(Vec<u8>),
    Eof,
    Signal(String),
    /// Client disconnected unexpectedly before process exit: kill the guest process
    /// and immediately reset the vsock stream so `read_frame` unblocks.
    Disconnect,
}

fn encode_frame(ftype: u8, flags: u8, payload: &[u8]) -> Result<Vec<u8>> {
    if payload.len() > TTY_MAX_PAYLOAD {
        bail!(
            "kwtty frame payload {} exceeds {}",
            payload.len(),
            TTY_MAX_PAYLOAD
        );
    }
    let mut out = Vec::with_capacity(4 + payload.len());
    out.push(ftype);
    out.push(flags);
    out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

fn push_opt(buf: &mut Vec<u8>, tag: u8, value: &[u8]) -> Result<()> {
    if value.len() > TTY_MAX_PAYLOAD {
        bail!("kwtty option {tag} value too large ({} bytes)", value.len());
    }
    buf.push(tag);
    buf.extend_from_slice(&(value.len() as u16).to_le_bytes());
    buf.extend_from_slice(value);
    Ok(())
}

fn encode_open_payload(
    program: &str,
    args: &[String],
    cwd: Option<&str>,
    user: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<Vec<u8>> {
    if program.is_empty() || program.contains('\0') {
        bail!("kwtty invalid program {program:?}");
    }
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(&TTY_VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // rows
    out.extend_from_slice(&0u16.to_le_bytes()); // cols
    out.extend_from_slice(&0u16.to_le_bytes()); // xpixel
    out.extend_from_slice(&0u16.to_le_bytes()); // ypixel

    for (k, v) in env {
        if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
            bail!("kwtty invalid env variable {k:?}");
        }
        let kv = format!("{k}={v}");
        push_opt(&mut out, 2, kv.as_bytes())?;
    }
    push_opt(&mut out, 131, program.as_bytes())?;
    for a in args {
        if a.contains('\0') {
            bail!("kwtty argument contains NUL");
        }
        push_opt(&mut out, 131, a.as_bytes())?;
    }
    if let Some(dir) = cwd {
        if dir.is_empty() || dir.contains('\0') {
            bail!("kwtty invalid cwd {dir:?}");
        }
        push_opt(&mut out, 132, dir.as_bytes())?;
    }
    push_opt(&mut out, 133, &[])?; // pipes = true

    let u = user.unwrap_or("");
    if u.contains('\0') || u.contains(':') || u.contains('\n') {
        bail!("kwtty invalid user {u:?}");
    }
    let user_tag = if u.is_empty() || u == "root" || u == "0" {
        7
    } else {
        7 | 128
    };
    push_opt(&mut out, user_tag, u.as_bytes())?;

    if out.len() > TTY_MAX_PAYLOAD {
        bail!("kwtty OPEN payload too large ({} bytes)", out.len());
    }
    Ok(out)
}

fn sanitize_error_msg(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .chars()
        .map(|c| {
            if c.is_control() && c != '\t' && c != '\n' {
                '?'
            } else {
                c
            }
        })
        .collect()
}

fn read_frame(stream: &VsockStream, deadline: Option<Instant>) -> io::Result<(u8, u8, Vec<u8>)> {
    let mut hdr = [0u8; 4];
    stream.read_exact_deadline(&mut hdr, deadline)?;
    let len = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
    let mut payload = vec![0u8; len];
    if len > 0 {
        stream.read_exact_deadline(&mut payload, deadline)?;
    }
    Ok((hdr[0], hdr[1], payload))
}

fn connect_kwtty_retry(vm: &Vm, deadline: Instant) -> Result<VsockStream> {
    loop {
        let now = Instant::now();
        if now >= deadline {
            bail!("kwtty: timed out connecting to vsock port {TTY_PORT}");
        }
        let rem = deadline - now;
        match vm.vsock_connect(TTY_PORT, rem) {
            Ok(stream) => return Ok(stream),
            Err(e) => {
                let msg = format!("{e:#}");
                if msg.contains("refused") || msg.contains("ConnectionRefused") {
                    let sleep_for = Duration::from_millis(15)
                        .min(deadline.saturating_duration_since(Instant::now()));
                    if sleep_for.is_zero() {
                        bail!("kwtty: timed out connecting to vsock port {TTY_PORT}");
                    }
                    std::thread::sleep(sleep_for);
                    continue;
                }
                return Err(anyhow!("kwtty vsock connect failed: {e:#}"));
            }
        }
    }
}

fn read_opened(stream: &VsockStream, deadline: Option<Instant>) -> Result<u32> {
    loop {
        let (ftype, flags, payload) = read_frame(stream, deadline)
            .map_err(|e| anyhow!("kwtty failed reading OPENED: {e}"))?;
        match ftype {
            FRAME_OPEN => {
                if payload.len() < OPENED_SIZE {
                    bail!("kwtty short OPENED frame ({} bytes)", payload.len());
                }
                let ver = u16::from_le_bytes([payload[0], payload[1]]);
                if ver != TTY_VERSION {
                    bail!("kwtty unsupported version {ver}");
                }
                let pid = u32::from_le_bytes([payload[6], payload[7], payload[8], payload[9]]);
                return Ok(pid);
            }
            FRAME_ERROR => {
                bail!("kwtty: {}", sanitize_error_msg(&payload));
            }
            _ => {
                if ftype == FRAME_DATA || ftype == FRAME_EXIT || (flags & 1) != 0 {
                    bail!("kwtty unexpected frame {ftype} before OPENED");
                }
            }
        }
    }
}

fn abort_exec(stream: &VsockStream) {
    if let Ok(kill) = encode_frame(FRAME_SIGNAL, 1, b"KILL") {
        let deadline = Instant::now() + Duration::from_millis(100);
        let _ = stream.write_all_deadline(&kill, Some(deadline));
    }
    stream.reset();
}

fn decode_exit_code(payload: &[u8]) -> Result<i32> {
    let [kind, status, ..] = *payload else {
        bail!("kwtty EXIT payload is truncated");
    };
    Ok(if kind == 0 {
        i32::from(status)
    } else {
        128 + i32::from(status)
    })
}

/// Run a command inside `vm` via `kwtty` pipes, streaming stdout/stderr to callbacks
/// and consuming stdin/signal/disconnect events from `stdin_rx`, with optional per-exec timeout.
///
/// Returns `Ok(exit_code)` where signal termination is encoded as `128 + sig` and
/// per-exec timeout returns `Ok(124)`.
pub fn run_exec_streaming<FOut, FErr>(
    vm: &Vm,
    opts: &ExecOptions,
    stdin_rx: mpsc::Receiver<StdinEvent>,
    exec_timeout: Option<Duration>,
    mut on_stdout: FOut,
    mut on_stderr: FErr,
) -> Result<i32>
where
    FOut: FnMut(&[u8]) -> Result<()>,
    FErr: FnMut(&[u8]) -> Result<()>,
{
    let open_deadline = Instant::now() + Duration::from_secs(15);
    let stream = connect_kwtty_retry(vm, open_deadline)?;
    let open_payload = encode_open_payload(
        &opts.program,
        &opts.args,
        opts.cwd.as_deref(),
        opts.user.as_deref(),
        &opts.env,
    )?;
    let open_frame = encode_frame(FRAME_OPEN, 0, &open_payload)?;
    stream
        .write_all_deadline(&open_frame, Some(open_deadline))
        .map_err(|e| anyhow!("kwtty write OPEN failed: {e}"))?;
    let _pid = match read_opened(&stream, Some(open_deadline)) {
        Ok(pid) => pid,
        Err(err) => {
            stream.reset();
            return Err(err);
        }
    };

    let exec_deadline = exec_timeout.and_then(|d| Instant::now().checked_add(d));
    let done_flag = Arc::new(AtomicBool::new(false));
    let aborted_flag = Arc::new(AtomicBool::new(false));
    let tx_done = Arc::clone(&done_flag);
    let tx_aborted = Arc::clone(&aborted_flag);
    let tx_stream = stream.clone();

    let tx_handle = std::thread::Builder::new()
        .name("cargo-unkernel-kwtty-tx".into())
        .spawn(move || {
            while let Ok(ev) = stdin_rx.recv() {
                if tx_done.load(Ordering::Acquire) {
                    break;
                }
                match ev {
                    StdinEvent::Data(bytes) => {
                        for chunk in bytes.chunks(TTY_MAX_WRITE) {
                            if let Ok(frame) = encode_frame(FRAME_DATA, 0, chunk)
                                && tx_stream.write_all_deadline(&frame, exec_deadline).is_err()
                            {
                                return;
                            }
                        }
                    }
                    StdinEvent::Eof => {
                        if let Ok(eof) = encode_frame(FRAME_STDIN_EOF, 0, &[]) {
                            let _ = tx_stream.write_all_deadline(&eof, exec_deadline);
                        }
                        // Stay alive to still deliver Signal or Disconnect events!
                    }
                    StdinEvent::Signal(sig_name) => {
                        if let Ok(frame) = encode_frame(FRAME_SIGNAL, 1, sig_name.as_bytes()) {
                            let _ = tx_stream.write_all_deadline(
                                &frame,
                                Some(Instant::now() + Duration::from_millis(200)),
                            );
                        }
                    }
                    StdinEvent::Disconnect => {
                        tx_aborted.store(true, Ordering::Release);
                        abort_exec(&tx_stream);
                        return;
                    }
                }
            }
        })
        .ok();

    let mut exit_code = 0i32;
    let mut timed_out = false;
    let mut loop_err: Option<anyhow::Error> = None;

    loop {
        match read_frame(&stream, exec_deadline) {
            Ok((FRAME_DATA, _, payload)) => {
                if let Err(err) = on_stdout(&payload) {
                    abort_exec(&stream);
                    loop_err = Some(err);
                    break;
                }
            }
            Ok((FRAME_STDERR, _, payload)) => {
                if let Err(err) = on_stderr(&payload) {
                    abort_exec(&stream);
                    loop_err = Some(err);
                    break;
                }
            }
            Ok((FRAME_EXIT, _, payload)) => {
                match decode_exit_code(&payload) {
                    Ok(code) => exit_code = code,
                    Err(err) => {
                        stream.reset();
                        loop_err = Some(err);
                    }
                }
                break;
            }
            Ok((FRAME_ERROR, _, payload)) => {
                stream.reset();
                loop_err = Some(anyhow!("kwtty error: {}", sanitize_error_msg(&payload)));
                break;
            }
            Ok((_, flags, _)) => {
                if (flags & 1) != 0 {
                    stream.reset();
                    loop_err = Some(anyhow!("kwtty unknown critical frame"));
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                abort_exec(&stream);
                timed_out = true;
                exit_code = 124;
                break;
            }
            Err(e) => {
                if aborted_flag.load(Ordering::Acquire) {
                    loop_err = Some(anyhow!("client disconnected; guest process killed"));
                } else {
                    stream.reset();
                    loop_err = Some(anyhow!("kwtty stream error before EXIT: {e}"));
                }
                break;
            }
        }
    }

    done_flag.store(true, Ordering::Release);
    if loop_err.is_none() && !timed_out {
        stream.close();
    }
    drop(tx_handle);

    if let Some(err) = loop_err {
        return Err(err);
    }
    Ok(exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_status_distinguishes_normal_exits_and_signals() {
        assert_eq!(decode_exit_code(&[0, 0]).unwrap(), 0);
        assert_eq!(decode_exit_code(&[0, 124]).unwrap(), 124);
        assert_eq!(decode_exit_code(&[1, 15]).unwrap(), 143);
    }

    #[test]
    fn incomplete_exit_status_is_not_a_success() {
        assert!(decode_exit_code(&[]).is_err());
        assert!(decode_exit_code(&[0]).is_err());
    }
}
