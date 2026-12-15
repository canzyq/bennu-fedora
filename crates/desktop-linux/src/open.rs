use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};

use rustix::fs::{access, Access};
use thiserror::Error;
use tokio::process::Command;

use crate::gio_runtime::GioRuntimeError;
use crate::terminal_emulators::{terminal_launcher, TerminalChoice};

const XDG_OPEN: &str = "xdg-open";
/// ELF 魔数与头字段常量（遵循 System V ABI / `<elf.h>`），用于在主程序侧轻量区分原生可执行文件与共享库。
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const ELFCLASS32: u8 = 1;
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const ELFDATA2MSB: u8 = 2;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const DT_NULL: u64 = 0;
const DT_FLAGS_1: u64 = 0x6fff_fffb;
const DF_1_PIE: u64 = 0x0800_0000;
const ELF32_HEADER_LEN: usize = 52;
const ELF64_HEADER_LEN: usize = 64;
const ELF32_PHDR_MIN_LEN: usize = 32;
const ELF64_PHDR_MIN_LEN: usize = 56;
/// 防畸形 ELF 声明超大表项导致无界分配：程序头表与动态段读取均施加固定上限。
const MAX_PROGRAM_HEADERS: usize = 256;
const MAX_PHENTSIZE: usize = 256;
const MAX_DYNAMIC_BYTES: usize = 64 * 1024;

/// 打开文件、把文件交给程序、开终端失败的原因；文案原样给用户看。
#[derive(Debug, Error)]
pub enum OpenError {
    #[error(transparent)]
    Runtime(#[from] GioRuntimeError),
    #[error("no application is set to open {mime_type} files such as {path:?}")]
    NoDefaultApplication { path: PathBuf, mime_type: String },
    #[error("application {desktop_id} is no longer installed")]
    ApplicationUnavailable { desktop_id: String },
    #[error("{command_line:?} is not a usable command: {reason}")]
    InvalidCommand {
        command_line: String,
        reason: String,
    },
    #[error("could not start {application}: {reason}")]
    Launch { application: String, reason: String },
    #[error(
        "opened with {application}, but could not make it the default for {mime_type}: {reason}"
    )]
    DefaultNotSaved {
        application: String,
        mime_type: String,
        reason: String,
    },
    #[error("could not find a usable terminal emulator ({terminal}) to run {application}")]
    TerminalUnavailable {
        application: String,
        terminal: TerminalChoice,
    },
    #[error("could not start terminal opener for {path:?}: {source}")]
    TerminalSpawn {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not find a usable terminal emulator ({terminal}) to open terminal at {path:?}")]
    TerminalDirectoryUnavailable {
        path: PathBuf,
        terminal: TerminalChoice,
    },
}

/// URL 不是文件系统路径，单独建错误概念，避免把链接伪装成 Path 复用 OpenError。
#[derive(Debug, Error)]
pub enum UrlOpenError {
    #[error("could not start xdg-open for {url:?}: {source}")]
    Spawn {
        url: String,
        #[source]
        source: std::io::Error,
    },
    #[error("xdg-open failed for {url:?} with status {status}")]
    Failed { url: String, status: ExitStatus },
}

pub async fn open_url(url: &str) -> Result<(), UrlOpenError> {
    let status = Command::new(XDG_OPEN)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map_err(|source| UrlOpenError::Spawn {
            url: url.to_owned(),
            source,
        })?;

    if status.success() {
        Ok(())
    } else {
        Err(UrlOpenError::Failed {
            url: url.to_owned(),
            status,
        })
    }
}

pub async fn open_terminal_at_directory(
    directory: impl AsRef<Path>,
    terminal: &TerminalChoice,
) -> Result<(), OpenError> {
    let directory = directory.as_ref().to_path_buf();
    let launcher = terminal_launcher(terminal).await?.ok_or_else(|| {
        OpenError::TerminalDirectoryUnavailable {
            path: directory.clone(),
            terminal: terminal.clone(),
        }
    })?;
    launcher
        .directory_command(&directory)
        .spawn()
        .map_err(|source| OpenError::TerminalSpawn {
            path: directory,
            source,
        })?;
    Ok(())
}

/// 判断 `path` 是否是当前用户可直接执行的原生 Linux ELF 二进制程序（含普通可执行、PIE、AppImage）。
/// 排除共享库（`.so` / 无 `PT_INTERP` 与 `DF_1_PIE` 的 `ET_DYN`）、文本脚本（仍交给默认编辑器）以及
/// 非 ELF 文件（如 NTFS 挂载盘上默认带 `+x` 的 `.exe`）。
pub fn is_native_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    if access(path, Access::EXEC_OK).is_err() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    is_elf_executable(&mut file, path)
}

/// 判断 `path` 是否是当前用户可执行、带 `#!` 解释器声明的脚本文件（如 `.sh`、`.py`）。
/// 要求同时满足可执行权限和 `#!` 头，避免 FAT/NTFS 挂载盘上默认带 `+x` 的普通文本误出「运行」菜单。
pub fn is_executable_script(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    if access(path, Access::EXEC_OK).is_err() {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut prefix = [0u8; 2];
    read_up_to(&mut file, &mut prefix) == 2 && prefix == *b"#!"
}

/// 在用户配置的终端里运行本地可执行程序或脚本（工作目录设为文件所在目录，并脱离当前进程组）。
pub async fn launch_executable_in_terminal(
    path: impl AsRef<Path>,
    terminal: &TerminalChoice,
) -> Result<(), OpenError> {
    let path = path.as_ref();
    let application = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    // 单个文件名不含路径分隔符时补 `./`，防止被终端或 execvp 当成 PATH 命令查找。
    let executable = if path.components().count() == 1 {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    };
    let launcher = terminal_launcher(terminal).await?.ok_or_else(|| {
        OpenError::TerminalUnavailable {
            application: application.clone(),
            terminal: terminal.clone(),
        }
    })?;
    let mut command = launcher.run_command(&executable);
    command.as_std_mut().process_group(0);
    command.spawn().map_err(|source| OpenError::Launch {
        application,
        reason: source.to_string(),
    })?;
    Ok(())
}

/// 直接运行本地原生可执行程序：与 Bennu 的标准输入输出及进程组断开，工作目录设为程序所在目录。
pub async fn launch_executable(path: impl AsRef<Path>) -> Result<(), OpenError> {
    let path = path.as_ref();
    // 单个文件名补 `./`，避免 `Command::new` 退回搜索 PATH 误启动其他同名程序。
    let executable = if path.components().count() == 1 {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    };
    let mut command = Command::new(&executable);
    if let Some(parent) = path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        command.current_dir(parent);
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.as_std_mut().process_group(0);
    command.spawn().map_err(|source| OpenError::Launch {
        application: path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string()),
        reason: source.to_string(),
    })?;
    Ok(())
}

/// 检查 ELF 头：传统 `ET_EXEC` 直接判定为可执行；现代 PIE 程序在 ELF 中类型为 `ET_DYN`，
/// 需排除共享库命名并进一步确认具备程序解释器（`PT_INTERP`）或 `DF_1_PIE` 标志。
fn is_elf_executable(file: &mut File, path: &Path) -> bool {
    let mut header = [0u8; ELF64_HEADER_LEN];
    let read = read_up_to(file, &mut header);
    if read < ELF32_HEADER_LEN || header[0..4] != ELF_MAGIC {
        return false;
    }
    let is_64 = match header[4] {
        ELFCLASS32 => false,
        ELFCLASS64 if read >= ELF64_HEADER_LEN => true,
        _ => return false,
    };
    let little_endian = match header[5] {
        ELFDATA2LSB => true,
        ELFDATA2MSB => false,
        _ => return false,
    };
    let e_type = read_u16(&header[16..18], little_endian);
    match e_type {
        ET_EXEC => true,
        ET_DYN => {
            if has_shared_library_name(path) {
                return false;
            }
            is_pie_elf(file, &header, is_64, little_endian)
        }
        _ => false,
    }
}

/// 排除 `.so` / `.so.<版本号>` 命名的共享库（例如 `libc.so.6` 自身也含 `PT_INTERP`，但不应双击运行）。
fn has_shared_library_name(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy();
        name.ends_with(".so") || name.contains(".so.")
    })
}

/// 遍历 ELF 程序头表判断 `ET_DYN` 是否为 PIE 可执行程序：优先识别动态 PIE 的 `PT_INTERP`，
/// 若缺失则继续检查 `PT_DYNAMIC` 段中是否置位了静态 PIE 的 `DF_1_PIE`。
fn is_pie_elf(file: &mut File, header: &[u8; ELF64_HEADER_LEN], is_64: bool, le: bool) -> bool {
    let (phoff, phentsize, phnum, min_phentsize) = if is_64 {
        (
            read_u64(&header[32..40], le),
            usize::from(read_u16(&header[54..56], le)),
            usize::from(read_u16(&header[56..58], le)),
            ELF64_PHDR_MIN_LEN,
        )
    } else {
        (
            u64::from(read_u32(&header[28..32], le)),
            usize::from(read_u16(&header[42..44], le)),
            usize::from(read_u16(&header[44..46], le)),
            ELF32_PHDR_MIN_LEN,
        )
    };
    if phoff == 0
        || phnum == 0
        || phnum > MAX_PROGRAM_HEADERS
        || phentsize < min_phentsize
        || phentsize > MAX_PHENTSIZE
    {
        return false;
    }
    let Some(table_len) = phnum.checked_mul(phentsize) else {
        return false;
    };
    if file.seek(SeekFrom::Start(phoff)).is_err() {
        return false;
    }
    let mut table = vec![0u8; table_len];
    if file.read_exact(&mut table).is_err() {
        return false;
    }

    let mut dynamic_segment = None;
    for entry in table.chunks_exact(phentsize) {
        let p_type = read_u32(&entry[0..4], le);
        if p_type == PT_INTERP {
            return true;
        }
        if p_type == PT_DYNAMIC && dynamic_segment.is_none() {
            let (offset, size) = if is_64 {
                (read_u64(&entry[8..16], le), read_u64(&entry[32..40], le))
            } else {
                (
                    u64::from(read_u32(&entry[4..8], le)),
                    u64::from(read_u32(&entry[16..20], le)),
                )
            };
            dynamic_segment = Some((offset, size));
        }
    }

    let Some((offset, size)) = dynamic_segment else {
        return false;
    };
    has_pie_dynamic_flag(file, offset, size, is_64, le)
}

/// 扫描受限长度的 `PT_DYNAMIC` 动态节，查找 `DT_FLAGS_1` 中的 `DF_1_PIE` 位。
fn has_pie_dynamic_flag(file: &mut File, offset: u64, size: u64, is_64: bool, le: bool) -> bool {
    let entry_len = if is_64 { 16 } else { 8 };
    let Ok(size) = usize::try_from(size) else {
        return false;
    };
    let read_len = size.min(MAX_DYNAMIC_BYTES);
    let aligned_len = read_len - (read_len % entry_len);
    if aligned_len == 0 || file.seek(SeekFrom::Start(offset)).is_err() {
        return false;
    }
    let mut section = vec![0u8; aligned_len];
    if file.read_exact(&mut section).is_err() {
        return false;
    }
    for entry in section.chunks_exact(entry_len) {
        let (tag, value) = if is_64 {
            (read_u64(&entry[0..8], le), read_u64(&entry[8..16], le))
        } else {
            (
                u64::from(read_u32(&entry[0..4], le)),
                u64::from(read_u32(&entry[4..8], le)),
            )
        };
        if tag == DT_NULL {
            break;
        }
        if tag == DT_FLAGS_1 && (value & DF_1_PIE) != 0 {
            return true;
        }
    }
    false
}

/// 尽力填满 `buffer`（遇到 `EINTR` 自动重试，文件较短或出错时返回已读字节数）。
fn read_up_to(file: &mut File, buffer: &mut [u8]) -> usize {
    let mut total = 0;
    while total < buffer.len() {
        match file.read(&mut buffer[total..]) {
            Ok(0) => break,
            Ok(count) => total += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    total
}

fn read_u16(bytes: &[u8], little_endian: bool) -> u16 {
    let array = [bytes[0], bytes[1]];
    if little_endian {
        u16::from_le_bytes(array)
    } else {
        u16::from_be_bytes(array)
    }
}

fn read_u32(bytes: &[u8], little_endian: bool) -> u32 {
    let array = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if little_endian {
        u32::from_le_bytes(array)
    } else {
        u32::from_be_bytes(array)
    }
}

fn read_u64(bytes: &[u8], little_endian: bool) -> u64 {
    let array = [
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ];
    if little_endian {
        u64::from_le_bytes(array)
    } else {
        u64::from_be_bytes(array)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    use tempfile::tempdir;

    use super::*;

    fn write_file(path: &Path, bytes: &[u8], mode: u32) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn elf64_header(e_type: u16, phoff: u64, phnum: u16) -> [u8; ELF64_HEADER_LEN] {
        let mut header = [0u8; ELF64_HEADER_LEN];
        header[0..4].copy_from_slice(&ELF_MAGIC);
        header[4] = ELFCLASS64;
        header[5] = ELFDATA2LSB;
        header[16..18].copy_from_slice(&e_type.to_le_bytes());
        header[32..40].copy_from_slice(&phoff.to_le_bytes());
        header[54..56].copy_from_slice(&(ELF64_PHDR_MIN_LEN as u16).to_le_bytes());
        header[56..58].copy_from_slice(&phnum.to_le_bytes());
        header
    }

    fn elf64_phdr(p_type: u32, p_offset: u64, p_filesz: u64) -> [u8; ELF64_PHDR_MIN_LEN] {
        let mut phdr = [0u8; ELF64_PHDR_MIN_LEN];
        phdr[0..4].copy_from_slice(&p_type.to_le_bytes());
        phdr[8..16].copy_from_slice(&p_offset.to_le_bytes());
        phdr[32..40].copy_from_slice(&p_filesz.to_le_bytes());
        phdr
    }

    #[test]
    fn recognizes_current_test_binary_as_native_executable() {
        let current = std::env::current_exe().unwrap();
        assert!(is_native_executable(&current));
    }

    #[test]
    fn recognizes_et_exec_and_pie_binaries_when_executable() {
        let dir = tempdir().unwrap();

        let et_exec = dir.path().join("blender");
        write_file(&et_exec, &elf64_header(ET_EXEC, 0, 0), 0o755);
        assert!(is_native_executable(&et_exec));

        let non_exec = dir.path().join("blender-no-exec");
        write_file(&non_exec, &elf64_header(ET_EXEC, 0, 0), 0o644);
        assert!(!is_native_executable(&non_exec));

        let mut pie_interp = Vec::new();
        pie_interp.extend_from_slice(&elf64_header(ET_DYN, ELF64_HEADER_LEN as u64, 1));
        pie_interp.extend_from_slice(&elf64_phdr(PT_INTERP, 0, 0));
        let pie_path = dir.path().join("blender-pie");
        write_file(&pie_path, &pie_interp, 0o755);
        assert!(is_native_executable(&pie_path));

        // 即使带有 PT_INTERP（例如 libc.so.6），共享库文件名也不按可执行程序直接启动。
        let shared_lib_named = dir.path().join("libc.so.6");
        write_file(&shared_lib_named, &pie_interp, 0o755);
        assert!(!is_native_executable(&shared_lib_named));

        // 静态 PIE：没有 PT_INTERP，但在 PT_DYNAMIC 中带 DF_1_PIE。
        let dyn_offset = (ELF64_HEADER_LEN + ELF64_PHDR_MIN_LEN) as u64;
        let mut static_pie = Vec::new();
        static_pie.extend_from_slice(&elf64_header(ET_DYN, ELF64_HEADER_LEN as u64, 1));
        static_pie.extend_from_slice(&elf64_phdr(PT_DYNAMIC, dyn_offset, 32));
        static_pie.extend_from_slice(&DT_FLAGS_1.to_le_bytes());
        static_pie.extend_from_slice(&DF_1_PIE.to_le_bytes());
        static_pie.extend_from_slice(&DT_NULL.to_le_bytes());
        static_pie.extend_from_slice(&0u64.to_le_bytes());
        let static_pie_path = dir.path().join("static-pie-app");
        write_file(&static_pie_path, &static_pie, 0o755);
        assert!(is_native_executable(&static_pie_path));
    }

    #[test]
    fn rejects_shared_libraries_scripts_and_non_elf_binaries() {
        let dir = tempdir().unwrap();

        let mut plain_dso = Vec::new();
        plain_dso.extend_from_slice(&elf64_header(ET_DYN, ELF64_HEADER_LEN as u64, 1));
        plain_dso.extend_from_slice(&elf64_phdr(1, 0, 0)); // PT_LOAD only
        let dso_path = dir.path().join("plugin");
        write_file(&dso_path, &plain_dso, 0o755);
        assert!(!is_native_executable(&dso_path));

        let script = dir.path().join("run.sh");
        write_file(&script, b"#!/bin/sh\necho hi\n", 0o755);
        assert!(!is_native_executable(&script));
        assert!(is_executable_script(&script));

        let non_exec_script = dir.path().join("notes.sh");
        write_file(&non_exec_script, b"#!/bin/sh\necho hi\n", 0o644);
        assert!(!is_executable_script(&non_exec_script));

        let plain_text_with_exec = dir.path().join("readme.txt");
        write_file(&plain_text_with_exec, b"hello world\n", 0o755);
        assert!(!is_executable_script(&plain_text_with_exec));

        let win_exe = dir.path().join("setup.exe");
        write_file(&win_exe, b"MZ\x90\x00\x03\x00\x00\x00", 0o755);
        assert!(!is_native_executable(&win_exe));
        assert!(!is_executable_script(&win_exe));

        let truncated = dir.path().join("broken");
        write_file(&truncated, b"\x7fELF\x02\x01", 0o755);
        assert!(!is_native_executable(&truncated));
    }

    #[tokio::test]
    async fn launch_executable_runs_program_with_parent_as_working_directory() {
        let dir = tempdir().unwrap();
        let script = dir.path().join("record-cwd");
        let output = dir.path().join("cwd.txt");
        write_file(
            &script,
            format!("#!/bin/sh\npwd > {}\n", output.display()).as_bytes(),
            0o755,
        );

        launch_executable(&script).await.unwrap();

        let mut recorded = None;
        for _ in 0..50 {
            if let Ok(content) = fs::read_to_string(&output) {
                let trimmed = content.trim();
                if !trimmed.is_empty() {
                    recorded = Some(trimmed.to_owned());
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert_eq!(
            recorded.as_deref(),
            Some(dir.path().canonicalize().unwrap().to_str().unwrap())
        );
    }

    #[tokio::test]
    async fn launch_executable_reports_launch_error_for_missing_binary() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("no-such-app");
        let error = launch_executable(&missing).await.unwrap_err();
        assert!(matches!(
            error,
            OpenError::Launch { application, .. } if application == "no-such-app"
        ));
    }
}
