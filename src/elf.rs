use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, bail};

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_X86_64: u16 = 62;
const EM_AARCH64: u16 = 183;
const PT_INTERP: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BinaryKind {
    /// 64-bit little-endian `aarch64` Linux ELF binary.
    ElfAarch64 {
        /// Dynamic interpreter path from `PT_INTERP`, or `None` for statically linked binaries.
        interpreter: Option<String>,
    },
    /// Script starting with `#!`.
    Script,
}

/// Inspect a host executable before booting the VM to provide fast, clear errors
/// when given a non-`aarch64` or host-native binary.
pub fn inspect_binary(path: &Path) -> Result<BinaryKind> {
    let meta = std::fs::metadata(path)
        .with_context(|| format!("binary not found or inaccessible: {}", path.display()))?;
    if !meta.is_file() {
        bail!(
            "target binary path is not a regular file: {}",
            path.display()
        );
    }

    let mut file =
        File::open(path).with_context(|| format!("failed to open binary: {}", path.display()))?;
    let mut hdr = [0u8; 64];
    let n = file.read(&mut hdr)?;
    if n < 2 {
        bail!("binary is empty or too small: {}", path.display());
    }

    if &hdr[..2] == b"#!" {
        return Ok(BinaryKind::Script);
    }

    if n >= 4 && &hdr[..4] == ELF_MAGIC {
        if n < 64 {
            bail!("truncated ELF header in {}", path.display());
        }
        let class = hdr[4];
        let endian = hdr[5];
        if class != ELFCLASS64 || endian != ELFDATA2LSB {
            bail!(
                "unsupported ELF format in {} (class={}, endian={}); expected 64-bit little-endian aarch64 ELF (e.g. --target aarch64-unknown-linux-musl)",
                path.display(),
                class,
                endian
            );
        }
        let machine = u16::from_le_bytes([hdr[18], hdr[19]]);
        match machine {
            EM_AARCH64 => {
                let interpreter = read_elf64_interp(&mut file, &hdr).ok().flatten();
                return Ok(BinaryKind::ElfAarch64 { interpreter });
            }
            EM_X86_64 => {
                bail!(
                    "{} is an x86_64 ELF binary, but unkernel defaults to an aarch64 Linux kernel.\n\
                     Build with: cargo test --target aarch64-unknown-linux-musl\n\
                     (or pass --skip-elf-check if using a custom x86_64 --bundle)",
                    path.display()
                );
            }
            other => {
                bail!(
                    "{} has unsupported ELF machine architecture ({other}); expected aarch64 ({EM_AARCH64}).\n\
                     Build with: cargo test --target aarch64-unknown-linux-musl",
                    path.display()
                );
            }
        }
    }

    if n >= 4 {
        let magic_be = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        if matches!(
            magic_be,
            0xfeed_face | 0xfeed_facf | 0xcefa_edfe | 0xcffa_edfe | 0xcafe_babe
        ) {
            bail!(
                "{} is a macOS Mach-O binary, not a Linux aarch64 ELF binary.\n\
                 Build with: cargo test --target aarch64-unknown-linux-musl",
                path.display()
            );
        }
    }
    if &hdr[..2] == b"MZ" {
        bail!(
            "{} is a Windows PE executable, not a Linux aarch64 ELF binary.\n\
             Build with: cargo test --target aarch64-unknown-linux-musl",
            path.display()
        );
    }

    bail!(
        "{} is not a recognized ELF executable or #! script (pass --skip-elf-check to override)",
        path.display()
    );
}

fn read_elf64_interp(file: &mut File, ehdr: &[u8; 64]) -> Result<Option<String>> {
    let e_phoff = u64::from_le_bytes(ehdr[32..40].try_into().unwrap());
    let e_phentsize = u16::from_le_bytes([ehdr[54], ehdr[55]]) as usize;
    let e_phnum = u16::from_le_bytes([ehdr[56], ehdr[57]]) as usize;

    if e_phoff == 0 || e_phentsize < 56 || e_phnum == 0 || e_phnum > 128 {
        return Ok(None);
    }

    let table_len = e_phentsize.saturating_mul(e_phnum);
    if table_len > 64 * 1024 {
        return Ok(None);
    }

    file.seek(SeekFrom::Start(e_phoff))?;
    let mut table = vec![0u8; table_len];
    file.read_exact(&mut table)?;

    for idx in 0..e_phnum {
        let entry = &table[idx * e_phentsize..(idx + 1) * e_phentsize];
        let p_type = u32::from_le_bytes(entry[0..4].try_into().unwrap());
        if p_type == PT_INTERP {
            let p_offset = u64::from_le_bytes(entry[8..16].try_into().unwrap());
            let p_filesz = u64::from_le_bytes(entry[32..40].try_into().unwrap()) as usize;
            if p_filesz == 0 || p_filesz > 1024 {
                return Ok(None);
            }
            file.seek(SeekFrom::Start(p_offset))?;
            let mut interp_bytes = vec![0u8; p_filesz];
            file.read_exact(&mut interp_bytes)?;
            let trimmed = interp_bytes
                .split(|&b| b == 0)
                .next()
                .unwrap_or(&interp_bytes);
            return Ok(Some(String::from_utf8_lossy(trimmed).into_owned()));
        }
    }
    Ok(None)
}

/// Return a helpful warning message if a dynamically linked binary's interpreter
/// is likely incompatible with the selected guest distro.
pub fn check_distro_compatibility(kind: &BinaryKind, distro: &str) -> Option<String> {
    let BinaryKind::ElfAarch64 {
        interpreter: Some(interp),
    } = kind
    else {
        return None;
    };

    if interp.contains("ld-linux-aarch64") && (distro == "alpine" || distro == "none") {
        return Some(format!(
            "binary is dynamically linked against glibc ({interp}), which is not present in distro {distro:?}; \
             consider using --distro debian or building static musl binaries (--target aarch64-unknown-linux-musl)"
        ));
    }
    if interp.contains("ld-musl-aarch64") && distro == "none" {
        return Some(format!(
            "binary is dynamically linked against musl ({interp}), which may be missing with --distro none; \
             use --distro alpine or static linking (-C target-feature=+crt-static)"
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn detects_static_aarch64_elf() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        let mut hdr = [0u8; 64];
        hdr[..4].copy_from_slice(ELF_MAGIC);
        hdr[4] = ELFCLASS64;
        hdr[5] = ELFDATA2LSB;
        hdr[18..20].copy_from_slice(&EM_AARCH64.to_le_bytes());
        std::fs::write(&path, hdr).unwrap();

        assert_eq!(
            inspect_binary(&path).unwrap(),
            BinaryKind::ElfAarch64 { interpreter: None }
        );
    }

    #[test]
    fn rejects_x86_64_elf_with_helpful_hint() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bin");
        let mut hdr = [0u8; 64];
        hdr[..4].copy_from_slice(ELF_MAGIC);
        hdr[4] = ELFCLASS64;
        hdr[5] = ELFDATA2LSB;
        hdr[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        std::fs::write(&path, hdr).unwrap();

        let err = inspect_binary(&path).unwrap_err().to_string();
        assert!(err.contains("x86_64"), "unexpected error: {err}");
        assert!(err.contains("aarch64-unknown-linux-musl"));
    }

    #[test]
    fn accepts_shebang_script() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script.sh");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "#!/bin/sh\necho hi").unwrap();
        assert_eq!(inspect_binary(&path).unwrap(), BinaryKind::Script);
    }

    #[test]
    fn warns_on_glibc_binary_with_alpine() {
        let kind = BinaryKind::ElfAarch64 {
            interpreter: Some("/lib/ld-linux-aarch64.so.1".to_string()),
        };
        let warn = check_distro_compatibility(&kind, "alpine").unwrap();
        assert!(warn.contains("glibc"));
        assert!(check_distro_compatibility(&kind, "debian").is_none());
    }
}
