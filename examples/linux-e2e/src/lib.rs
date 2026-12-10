use std::ffi::CStr;
use std::io;

#[derive(Debug, Clone)]
pub struct UnameInfo {
    pub sysname: String,
    pub release: String,
    pub machine: String,
}

pub fn uname() -> io::Result<UnameInfo> {
    let mut raw: libc::utsname = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::uname(&mut raw) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let to_str = |buf: &[libc::c_char]| -> String {
        unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    };
    Ok(UnameInfo {
        sysname: to_str(&raw.sysname),
        release: to_str(&raw.release),
        machine: to_str(&raw.machine),
    })
}

/// Exercise Linux `epoll_create1` / `epoll_ctl` / `epoll_wait` over a pipe.
pub fn epoll_roundtrip(payload: &[u8]) -> io::Result<Vec<u8>> {
    let mut fds = [0 as libc::c_int; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (rfd, wfd) = (fds[0], fds[1]);

    let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if epfd < 0 {
        unsafe {
            libc::close(rfd);
            libc::close(wfd);
        }
        return Err(io::Error::last_os_error());
    }

    let mut ev = libc::epoll_event {
        events: libc::EPOLLIN as u32,
        u64: rfd as u64,
    };
    let ctl = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, rfd, &mut ev) };
    if ctl != 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(epfd);
            libc::close(rfd);
            libc::close(wfd);
        }
        return Err(err);
    }

    let written = unsafe { libc::write(wfd, payload.as_ptr().cast(), payload.len()) };
    if written < 0 {
        let err = io::Error::last_os_error();
        unsafe {
            libc::close(epfd);
            libc::close(rfd);
            libc::close(wfd);
        }
        return Err(err);
    }

    let mut events = [libc::epoll_event { events: 0, u64: 0 }; 4];
    let ready = unsafe { libc::epoll_wait(epfd, events.as_mut_ptr(), events.len() as i32, 2_000) };
    if ready <= 0 {
        let err = if ready == 0 {
            io::Error::new(io::ErrorKind::TimedOut, "epoll_wait timed out")
        } else {
            io::Error::last_os_error()
        };
        unsafe {
            libc::close(epfd);
            libc::close(rfd);
            libc::close(wfd);
        }
        return Err(err);
    }

    assert_eq!(events[0].u64, rfd as u64);
    assert_ne!(events[0].events & (libc::EPOLLIN as u32), 0);

    let mut buf = vec![0u8; payload.len()];
    let n = unsafe { libc::read(rfd, buf.as_mut_ptr().cast(), buf.len()) };
    unsafe {
        libc::close(epfd);
        libc::close(rfd);
        libc::close(wfd);
    }
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    buf.truncate(n as usize);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::Path;

    #[test]
    fn runs_on_real_linux_7_aarch64_kernel() {
        let info = uname().expect("uname syscall");
        assert_eq!(info.sysname, "Linux");
        assert_eq!(info.machine, "aarch64");
        assert!(
            info.release.starts_with("7.") || info.release.starts_with("6."),
            "unexpected kernel release: {}",
            info.release
        );
    }

    #[test]
    fn reads_proc_self_status_and_version() {
        let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
        assert!(status.contains("Pid:"), "missing Pid in /proc/self/status");
        assert!(
            status.contains("VmRSS:") || status.contains("State:"),
            "unexpected /proc/self/status"
        );
        let version = fs::read_to_string("/proc/version").expect("read /proc/version");
        assert!(version.contains("Linux version"));
    }

    #[test]
    fn linux_epoll_pipe_roundtrip_works() {
        let msg = b"hello-epoll-on-unkernel";
        let got = epoll_roundtrip(msg).expect("epoll roundtrip");
        assert_eq!(got, msg);
    }

    #[test]
    fn linux_filesystem_permissions_and_symlinks() {
        let base = std::env::temp_dir().join(format!("linux-e2e-fs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let file = base.join("sample.sh");
        fs::write(&file, b"#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
        let mode = fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        let link = base.join("sample-link");
        symlink(&file, &link).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), file);
        assert_eq!(fs::read_to_string(&link).unwrap(), "#!/bin/sh\necho ok\n");

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn workspace_fixture_accessible_via_cwd_and_manifest_dir() {
        let from_cwd = fs::read_to_string("fixtures/hello.txt").expect("read via relative cwd");
        assert_eq!(from_cwd.trim(), "hello from linux-e2e fixture!");

        let runtime_dir =
            std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR runtime env");
        let from_runtime = fs::read_to_string(Path::new(&runtime_dir).join("fixtures/hello.txt"))
            .expect("read via runtime CARGO_MANIFEST_DIR");
        assert_eq!(from_runtime.trim(), "hello from linux-e2e fixture!");

        // Compile-time env!("CARGO_MANIFEST_DIR") works when Unix host paths are mirrored!
        let compile_dir = env!("CARGO_MANIFEST_DIR");
        if Path::new(compile_dir).is_absolute() && compile_dir.starts_with('/') {
            let from_compile =
                fs::read_to_string(Path::new(compile_dir).join("fixtures/hello.txt"))
                    .expect("read via compile-time env!(CARGO_MANIFEST_DIR)");
            assert_eq!(from_compile.trim(), "hello from linux-e2e fixture!");
        }
    }

    #[test]
    fn cargo_pkg_env_is_forwarded() {
        assert_eq!(std::env::var("CARGO_PKG_NAME").as_deref(), Ok("linux-e2e"));
    }
}
