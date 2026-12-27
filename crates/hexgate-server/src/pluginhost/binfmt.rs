//! Pure-Rust executable binary format (ELF / Mach-O / Universal Fat / PE)
//! architecture validator and Go-compatible host platform identifiers.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use hexgate_core::{HexError, Result};

/// Maximum header bytes needed to inspect ELF, Mach-O (incl. Universal Fat), or PE headers.
const HEADER_PROBE_BYTES: usize = 64 * 1024;

/// Parsed executable OS and supported CPU architecture list (Go `GOOS`/`GOARCH` conventions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryInfo {
    pub os: String,
    pub arches: Vec<String>,
}

/// Returns the current operating system name matching Go's `runtime.GOOS`
/// (`"darwin"`, `"linux"`, `"windows"`, etc.).
pub fn host_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        "freebsd" => "freebsd",
        "openbsd" => "openbsd",
        "netbsd" => "netbsd",
        "dragonfly" => "dragonfly",
        "solaris" => "solaris",
        "android" => "android",
        other => other,
    }
}

/// Returns the current CPU architecture name matching Go's `runtime.GOARCH`
/// (`"amd64"`, `"arm64"`, `"386"`, `"arm"`, `"riscv64"`, etc.).
pub fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "arm" => "arm",
        "riscv64" => "riscv64",
        "powerpc64" => {
            if cfg!(target_endian = "little") {
                "ppc64le"
            } else {
                "ppc64"
            }
        }
        "s390x" => "s390x",
        "loongarch64" => "loong64",
        "mips" => "mips",
        "mips64" => "mips64",
        other => other,
    }
}

/// Returns the canonical host platform key `"{os}/{arch}"`, e.g. `"darwin/arm64"` or `"linux/amd64"`.
pub fn host_platform() -> String {
    format!("{}/{}", host_os(), host_arch())
}

/// Inspects raw executable bytes and extracts its target OS and architecture(s).
pub fn inspect_binary(data: &[u8]) -> Result<BinaryInfo> {
    if let Some(info) = parse_elf(data) {
        return Ok(info);
    }
    if let Some(info) = parse_macho_fat(data) {
        return Ok(info);
    }
    if let Some(info) = parse_macho_thin(data) {
        return Ok(info);
    }
    if let Some(info) = parse_pe(data) {
        return Ok(info);
    }
    Err(HexError::InvalidInput(
        "上传的文件不是有效的可执行插件二进制（未识别为 ELF / Mach-O / PE 格式）".into(),
    ))
}

/// Validates that `data` is an executable binary matching `expected_os` and `expected_arch`.
pub fn validate_binary_for_platform(
    data: &[u8],
    expected_os: &str,
    expected_arch: &str,
) -> Result<()> {
    let info = inspect_binary(data)?;
    let exp_os = expected_os.trim().to_ascii_lowercase();
    let exp_arch = expected_arch.trim().to_ascii_lowercase();
    if info.os == exp_os && info.arches.iter().any(|a| a == &exp_arch) {
        return Ok(());
    }
    Err(HexError::InvalidInput(format!(
        "插件架构不匹配：检测到 {}/{}，当前运行环境为 {}/{}",
        info.os,
        info.arches.join("+"),
        exp_os,
        exp_arch
    )))
}

/// Validates that `data` is an executable binary matching the current host platform.
pub fn validate_binary_for_current_platform(data: &[u8]) -> Result<()> {
    validate_binary_for_platform(data, host_os(), host_arch())
}

/// Reads the header prefix of a file on disk and parses its executable format.
pub fn inspect_binary_file(path: &Path) -> Result<BinaryInfo> {
    let mut file = File::open(path).map_err(|e| {
        HexError::InvalidInput(format!(
            "无法读取插件二进制文件 {}: {e}",
            path.display()
        ))
    })?;
    let mut buf = Vec::with_capacity(4096);
    file.by_ref()
        .take(HEADER_PROBE_BYTES as u64)
        .read_to_end(&mut buf)?;
    inspect_binary(&buf)
}

/// Validates that a file on disk is an executable binary matching the current host platform.
pub fn validate_binary_file_for_current_platform(path: &Path) -> Result<()> {
    let mut file = File::open(path).map_err(|e| {
        HexError::InvalidInput(format!(
            "无法读取插件二进制文件 {}: {e}",
            path.display()
        ))
    })?;
    let mut buf = Vec::with_capacity(4096);
    file.by_ref()
        .take(HEADER_PROBE_BYTES as u64)
        .read_to_end(&mut buf)?;
    validate_binary_for_current_platform(&buf)
}

fn parse_elf(data: &[u8]) -> Option<BinaryInfo> {
    if data.len() < 20 || &data[0..4] != b"\x7fELF" {
        return None;
    }
    let ei_class = data[4]; // 1 = ELF32, 2 = ELF64
    let ei_data = data[5]; // 1 = LE, 2 = BE
    if (ei_class != 1 && ei_class != 2) || (ei_data != 1 && ei_data != 2) {
        return None;
    }
    let e_machine = if ei_data == 1 {
        u16::from_le_bytes([data[18], data[19]])
    } else {
        u16::from_be_bytes([data[18], data[19]])
    };
    let arch = match e_machine {
        0x003E => "amd64".to_owned(),
        0x00B7 => "arm64".to_owned(),
        0x0003 => "386".to_owned(),
        0x0028 => "arm".to_owned(),
        0x00F3 => "riscv64".to_owned(),
        0x0015 => {
            if ei_data == 1 {
                "ppc64le".to_owned()
            } else {
                "ppc64".to_owned()
            }
        }
        0x0016 => "s390x".to_owned(),
        0x0102 => "loong64".to_owned(),
        other => format!("0x{other:04x}"),
    };
    Some(BinaryInfo {
        os: "linux".to_owned(),
        arches: vec![arch],
    })
}

fn parse_macho_fat(data: &[u8]) -> Option<BinaryInfo> {
    if data.len() < 8 {
        return None;
    }
    let magic = &data[0..4];
    let (is_be, entry_size) = match magic {
        [0xCA, 0xFE, 0xBA, 0xBE] => (true, 20usize),  // FAT_MAGIC (BE)
        [0xBE, 0xBA, 0xFE, 0xCA] => (false, 20usize), // FAT_CIGAM (LE)
        [0xCA, 0xFE, 0xBA, 0xBF] => (true, 32usize),  // FAT_MAGIC_64 (BE)
        [0xBF, 0xBA, 0xFE, 0xCA] => (false, 32usize), // FAT_CIGAM_64 (LE)
        _ => return None,
    };

    let nfat_arch = read_u32(data, 4, is_be)? as usize;
    // Reject empty or absurdly large arch counts (also filters Java .class files sharing 0xCAFEBABE).
    if nfat_arch == 0 || nfat_arch > 32 {
        return None;
    }
    let needed = 8usize.checked_add(nfat_arch.checked_mul(entry_size)?)?;
    if data.len() < needed {
        return None;
    }

    let mut arches = Vec::with_capacity(nfat_arch);
    for i in 0..nfat_arch {
        let offset = 8 + i * entry_size;
        let cpu_type = read_u32(data, offset, is_be)?;
        let arch = macho_cpu_to_go_arch(cpu_type)?;
        if !arches.iter().any(|existing| existing == &arch) {
            arches.push(arch);
        }
    }
    if arches.is_empty() {
        return None;
    }
    Some(BinaryInfo {
        os: "darwin".to_owned(),
        arches,
    })
}

fn parse_macho_thin(data: &[u8]) -> Option<BinaryInfo> {
    if data.len() < 28 {
        return None;
    }
    let is_be = match &data[0..4] {
        [0xCF, 0xFA, 0xED, 0xFE] => false, // MH_MAGIC_64 (LE, 0xFEEDFACF)
        [0xFE, 0xED, 0xFA, 0xCF] => true,  // MH_MAGIC_64 (BE)
        [0xCE, 0xFA, 0xED, 0xFE] => false, // MH_MAGIC (32-bit LE, 0xFEEDFACE)
        [0xFE, 0xED, 0xFA, 0xCE] => true,  // MH_MAGIC (32-bit BE)
        _ => return None,
    };
    let cpu_type = read_u32(data, 4, is_be)?;
    let arch = macho_cpu_to_go_arch(cpu_type)
        .unwrap_or_else(|| format!("0x{cpu_type:08x}"));
    Some(BinaryInfo {
        os: "darwin".to_owned(),
        arches: vec![arch],
    })
}

fn macho_cpu_to_go_arch(cpu_type: u32) -> Option<String> {
    match cpu_type {
        0x0100_0007 => Some("amd64".to_owned()), // CPU_TYPE_X86_64
        0x0100_000C | 0x0200_000C => Some("arm64".to_owned()), // CPU_TYPE_ARM64 / ARM64_32
        0x0000_0007 => Some("386".to_owned()),   // CPU_TYPE_X86
        0x0000_000C => Some("arm".to_owned()),   // CPU_TYPE_ARM
        0x0000_0012 => Some("ppc".to_owned()),   // CPU_TYPE_POWERPC
        0x0100_0012 => Some("ppc64".to_owned()), // CPU_TYPE_POWERPC64
        _ => None,
    }
}

fn parse_pe(data: &[u8]) -> Option<BinaryInfo> {
    if data.len() < 64 || &data[0..2] != b"MZ" {
        return None;
    }
    let pe_offset = u32::from_le_bytes([data[0x3C], data[0x3D], data[0x3E], data[0x3F]]) as usize;
    let end = pe_offset.checked_add(6)?;
    if end > data.len() || &data[pe_offset..pe_offset + 4] != b"PE\0\0" {
        return None;
    }
    let machine = u16::from_le_bytes([data[pe_offset + 4], data[pe_offset + 5]]);
    let arch = match machine {
        0x8664 => "amd64".to_owned(),
        0xAA64 => "arm64".to_owned(),
        0x014C => "386".to_owned(),
        0x01C0 | 0x01C4 => "arm".to_owned(),
        other => format!("0x{other:04x}"),
    };
    Some(BinaryInfo {
        os: "windows".to_owned(),
        arches: vec![arch],
    })
}

fn read_u32(data: &[u8], offset: usize, is_be: bool) -> Option<u32> {
    let slice = data.get(offset..offset + 4)?;
    let arr = [slice[0], slice[1], slice[2], slice[3]];
    Some(if is_be {
        u32::from_be_bytes(arr)
    } else {
        u32::from_le_bytes(arr)
    })
}

/// Builds a minimal valid executable header for the requested `(os, arch)` — useful in tests.
#[cfg(test)]
pub(crate) fn make_synthetic_binary(os: &str, arch: &str) -> Vec<u8> {
    match os {
        "linux" => {
            let mut buf = vec![0u8; 64];
            buf[0..4].copy_from_slice(b"\x7fELF");
            buf[4] = if arch == "386" || arch == "arm" { 1 } else { 2 };
            buf[5] = 1; // LE
            let machine: u16 = match arch {
                "amd64" => 0x003E,
                "arm64" => 0x00B7,
                "386" => 0x0003,
                "arm" => 0x0028,
                "riscv64" => 0x00F3,
                _ => 0x003E,
            };
            buf[18..20].copy_from_slice(&machine.to_le_bytes());
            buf
        }
        "darwin" => {
            let mut buf = vec![0u8; 64];
            let is_32 = arch == "386" || arch == "arm";
            if is_32 {
                buf[0..4].copy_from_slice(&[0xCE, 0xFA, 0xED, 0xFE]);
            } else {
                buf[0..4].copy_from_slice(&[0xCF, 0xFA, 0xED, 0xFE]);
            }
            let cpu: u32 = match arch {
                "amd64" => 0x0100_0007,
                "arm64" => 0x0100_000C,
                "386" => 0x0000_0007,
                "arm" => 0x0000_000C,
                _ => 0x0100_000C,
            };
            buf[4..8].copy_from_slice(&cpu.to_le_bytes());
            buf
        }
        "windows" => {
            let mut buf = vec![0u8; 128];
            buf[0..2].copy_from_slice(b"MZ");
            let pe_off: u32 = 0x40;
            buf[0x3C..0x40].copy_from_slice(&pe_off.to_le_bytes());
            buf[0x40..0x44].copy_from_slice(b"PE\0\0");
            let machine: u16 = match arch {
                "amd64" => 0x8664,
                "arm64" => 0xAA64,
                "386" => 0x014C,
                _ => 0x8664,
            };
            buf[0x44..0x46].copy_from_slice(&machine.to_le_bytes());
            buf
        }
        _ => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_fat_macho(cpus: &[u32]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]); // FAT_MAGIC BE
        buf.extend_from_slice(&(cpus.len() as u32).to_be_bytes());
        for &cpu in cpus {
            buf.extend_from_slice(&cpu.to_be_bytes()); // cputype
            buf.extend_from_slice(&0u32.to_be_bytes()); // cpusubtype
            buf.extend_from_slice(&4096u32.to_be_bytes()); // offset
            buf.extend_from_slice(&1024u32.to_be_bytes()); // size
            buf.extend_from_slice(&12u32.to_be_bytes()); // align
        }
        buf
    }

    #[test]
    fn host_platform_matches_go_conventions() {
        let platform = host_platform();
        assert_eq!(platform, format!("{}/{}", host_os(), host_arch()));
        assert!(!host_os().is_empty());
        assert!(!host_arch().is_empty());
        assert_ne!(host_os(), "macos");
        assert_ne!(host_arch(), "x86_64");
        assert_ne!(host_arch(), "aarch64");
    }

    #[test]
    fn elf_amd64_arm64_riscv64_and_be_validation() {
        let elf_amd64 = make_synthetic_binary("linux", "amd64");
        assert!(validate_binary_for_platform(&elf_amd64, "linux", "amd64").is_ok());
        assert!(validate_binary_for_platform(&elf_amd64, "linux", "arm64").is_err());
        assert!(validate_binary_for_platform(&elf_amd64, "darwin", "amd64").is_err());

        let elf_arm64 = make_synthetic_binary("linux", "arm64");
        assert!(validate_binary_for_platform(&elf_arm64, "linux", "arm64").is_ok());

        let elf_riscv = make_synthetic_binary("linux", "riscv64");
        assert!(validate_binary_for_platform(&elf_riscv, "linux", "riscv64").is_ok());

        // Big-endian ELF 32-bit ARM
        let mut elf_be_arm = vec![0u8; 64];
        elf_be_arm[0..4].copy_from_slice(b"\x7fELF");
        elf_be_arm[4] = 1;
        elf_be_arm[5] = 2; // BE
        elf_be_arm[18..20].copy_from_slice(&0x0028u16.to_be_bytes());
        assert!(validate_binary_for_platform(&elf_be_arm, "linux", "arm").is_ok());
    }

    #[test]
    fn macho_thin_and_universal_fat_validation() {
        let arm64 = make_synthetic_binary("darwin", "arm64");
        assert!(validate_binary_for_platform(&arm64, "darwin", "arm64").is_ok());
        assert!(validate_binary_for_platform(&arm64, "darwin", "amd64").is_err());

        let amd64 = make_synthetic_binary("darwin", "amd64");
        assert!(validate_binary_for_platform(&amd64, "darwin", "amd64").is_ok());

        // Universal Fat binary containing both x86_64 and arm64 slices
        let fat = make_fat_macho(&[0x0100_0007, 0x0100_000C]);
        assert!(validate_binary_for_platform(&fat, "darwin", "amd64").is_ok());
        assert!(validate_binary_for_platform(&fat, "darwin", "arm64").is_ok());
        assert!(validate_binary_for_platform(&fat, "linux", "arm64").is_err());
        assert!(validate_binary_for_platform(&fat, "darwin", "386").is_err());

        // Big-endian thin Mach-O 64-bit arm64
        let mut be_macho = vec![0u8; 32];
        be_macho[0..4].copy_from_slice(&[0xFE, 0xED, 0xFA, 0xCF]);
        be_macho[4..8].copy_from_slice(&0x0100_000Cu32.to_be_bytes());
        assert!(validate_binary_for_platform(&be_macho, "darwin", "arm64").is_ok());
    }

    #[test]
    fn pe_amd64_arm64_and_386_validation() {
        let pe_amd64 = make_synthetic_binary("windows", "amd64");
        assert!(validate_binary_for_platform(&pe_amd64, "windows", "amd64").is_ok());
        assert!(validate_binary_for_platform(&pe_amd64, "windows", "arm64").is_err());
        assert!(validate_binary_for_platform(&pe_amd64, "linux", "amd64").is_err());

        let pe_arm64 = make_synthetic_binary("windows", "arm64");
        assert!(validate_binary_for_platform(&pe_arm64, "windows", "arm64").is_ok());

        let pe_386 = make_synthetic_binary("windows", "386");
        assert!(validate_binary_for_platform(&pe_386, "windows", "386").is_ok());
    }

    #[test]
    fn rejects_plain_text_scripts_and_truncated_headers() {
        let script = b"#!/bin/sh\necho hello\n";
        let err = validate_binary_for_current_platform(script).unwrap_err();
        assert!(matches!(err, HexError::InvalidInput(_)));
        assert!(err.to_string().contains("ELF / Mach-O / PE"));

        let empty: &[u8] = &[];
        assert!(matches!(
            validate_binary_for_current_platform(empty),
            Err(HexError::InvalidInput(_))
        ));

        // Java .class file magic (0xCAFEBABE + minor=0, major=61) must NOT be accepted as Mach-O Fat
        let mut java_class = vec![0xCA, 0xFE, 0xBA, 0xBE, 0x00, 0x00, 0x00, 0x3D];
        java_class.extend_from_slice(&[0u8; 64]);
        assert!(matches!(
            validate_binary_for_platform(&java_class, "darwin", "arm64"),
            Err(HexError::InvalidInput(_))
        ));
    }

    #[test]
    fn current_platform_synthetic_binary_passes() {
        let bin = make_synthetic_binary(host_os(), host_arch());
        assert!(validate_binary_for_current_platform(&bin).is_ok());
    }
}
