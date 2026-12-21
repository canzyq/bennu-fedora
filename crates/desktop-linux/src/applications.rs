//! 程序和文件类型的关联：哪些程序能打开某种类型、默认是哪个、设默认、把文件交给程序。规则（各层
//! mimeapps.list、桌面专属列表、父类型、`TryExec`/`Hidden`/`OnlyShowIn`）全交给 GIO，和系统里别的
//! 程序看到的一样。文件类型由调用方给：全程序只有一个判类型的地方，图标、属性和这里对得上。
//! 都在 GIO 线程上做，跨线程只带名字和 desktop ID。

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use gio::glib;
use gio::prelude::*;
use gio_unix::prelude::*;
use gio_unix::DesktopAppInfo;

use crate::command_line::split_command_line;
use crate::desktop_file::DesktopFile;
use crate::gio_runtime::run_on_gio_thread;
use crate::open::OpenError;
use crate::terminal_emulators::{terminal_launcher_now, TerminalChoice};

const DESKTOP_ENTRY: &str = "Desktop Entry";
/// 每个图标主题最后都退到它（Icon Theme 规范）。
const FALLBACK_ICON_THEME: &str = "hicolor";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Application {
    pub desktop_id: String,
    pub name: String,
    pub icon: Option<ApplicationIcon>,
}

/// 程序的图标：主题里的名字（GIO 已去掉旧写法带的 `.png` 这类后缀），或者直接给的文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplicationIcon {
    Named(String),
    File(PathBuf),
}

/// 能打开某种类型的程序；同一个程序只出现在最前面的那一组。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeApplications {
    pub default: Option<Application>,
    /// 声明了这种类型的。
    pub recommended: Vec<Application>,
    /// 只声明了它的父类型的（例如 markdown 的纯文本编辑器）。
    pub related: Vec<Application>,
}

/// 用什么打开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplicationLaunch {
    /// 装了的程序的 desktop ID。
    Installed(String),
    /// 本地 `.desktop` 应用快捷方式（如解压目录里的便携应用快捷方式）。设为默认时会自动补齐
    /// 同目录可执行路径与图标，并注册到 `$XDG_DATA_HOME/applications/`。
    DesktopFile { path: PathBuf, host: CommandHost },
    /// 用户输入的命令：按 `Exec` 的规则切参数、展开 `%f` 这类字段码，没写文件字段码时文件加在
    /// 最后；不经 shell。
    Command {
        command_line: String,
        host: CommandHost,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandHost {
    Direct,
    /// 在设置里选的终端里跑。
    Terminal,
}

/// `languages` 是程序名的本地化标签，先具体后笼统。
pub async fn applications_for_type(
    mime_type: String,
    languages: &'static [&'static str],
) -> Result<TypeApplications, OpenError> {
    let applications = run_on_gio_thread(move |_| async move {
        let mut listed = HashSet::new();
        let mut unlisted = |apps: Vec<gio::AppInfo>| {
            apps.into_iter()
                .filter(opens_files)
                .filter_map(|app| application(&app, languages))
                .filter(|application| listed.insert(application.desktop_id.clone()))
                .collect::<Vec<_>>()
        };
        let default = unlisted(
            gio::AppInfo::default_for_type(&mime_type, false)
                .into_iter()
                .collect(),
        )
        .pop();
        let recommended = unlisted(gio::AppInfo::recommended_for_type(&mime_type));
        let related = unlisted(gio::AppInfo::fallback_for_type(&mime_type));
        TypeApplications {
            default,
            recommended,
            related,
        }
    })
    .await?;
    Ok(applications)
}

/// 系统里所有该显示、能接文件的程序，按名字排好。
pub async fn other_applications(
    languages: &'static [&'static str],
) -> Result<Vec<Application>, OpenError> {
    let applications = run_on_gio_thread(move |_| async move {
        let mut applications = gio::AppInfo::all()
            .into_iter()
            .filter(|app| app.should_show() && opens_files(app))
            .filter_map(|app| application(&app, languages))
            .collect::<Vec<_>>();
        applications.sort_by_cached_key(|application| application.name.to_lowercase());
        applications
    })
    .await?;
    Ok(applications)
}

/// `mime_type` 的默认程序；没有为 None。
pub async fn default_application(
    mime_type: String,
    languages: &'static [&'static str],
) -> Result<Option<Application>, OpenError> {
    let application = run_on_gio_thread(move |_| async move {
        gio::AppInfo::default_for_type(&mime_type, false)
            .and_then(|app| application(&app, languages))
    })
    .await?;
    Ok(application)
}

/// 判断 `.desktop` 文本内容是否是可启动的应用快捷方式（`Type=Application` 且带有非空 `Exec`）。
pub fn is_application_desktop_entry(text: &str) -> bool {
    let Ok(file) = DesktopFile::parse(text) else {
        return false;
    };
    file.value(DESKTOP_ENTRY, "Type").as_deref() == Some("Application")
        && file
            .value(DESKTOP_ENTRY, "Exec")
            .is_some_and(|exec| !exec.trim().is_empty())
}

/// 启动本地 `.desktop` 应用快捷方式（`Type=Application`）：遵守 `Exec`、`Path`、`Terminal` 键；
/// 若 `Exec` 的程序不在 `PATH` 中，会尝试在 `.desktop` 所在目录寻找同名可执行文件（兼容解压包里的便携快捷方式）。
pub async fn launch_desktop_entry(
    path: impl AsRef<Path>,
    terminal: &TerminalChoice,
) -> Result<(), OpenError> {
    let path = path.as_ref().to_path_buf();
    let terminal = terminal.clone();
    run_on_gio_thread(move |_| async move {
        let (key_file, display_name) = load_portable_desktop_keyfile(&path, false, true)?;
        Program::PortableDesktop {
            key_file,
            display_name,
        }
        .start(&[], &terminal)
    })
    .await?
}

/// 读取本地 `Type=Application` `.desktop` 文件并补齐便携目录中的相对路径：
/// - `preserve_file_codes` 为 true 时保留文件字段码（没写则补 `%F`），并尝试将相对 `Icon` 解析为同目录图标文件；
/// - `set_default_working_dir` 为 true 且未写 `Path` 时，把 `.desktop` 所在目录设为默认工作目录。
fn load_portable_desktop_keyfile(
    desktop_path: &Path,
    preserve_file_codes: bool,
    set_default_working_dir: bool,
) -> Result<(glib::KeyFile, String), OpenError> {
    let fallback_name = desktop_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| desktop_path.display().to_string());
    let key_file = glib::KeyFile::new();
    key_file
        .load_from_file(desktop_path, glib::KeyFileFlags::KEEP_TRANSLATIONS)
        .map_err(|error| OpenError::Launch {
            application: fallback_name.clone(),
            reason: error.message().to_owned(),
        })?;
    let display_name = key_file
        .string(DESKTOP_ENTRY, "Name")
        .map(String::from)
        .unwrap_or_else(|_| fallback_name.clone());
    let not_started = |reason: String| OpenError::Launch {
        application: display_name.clone(),
        reason,
    };
    if key_file.string(DESKTOP_ENTRY, "Type").as_deref() != Ok("Application") {
        return Err(not_started(
            "the desktop entry is not an application".to_owned(),
        ));
    }
    resolve_sibling_exec(
        &key_file,
        desktop_path,
        preserve_file_codes,
        set_default_working_dir,
    );
    if preserve_file_codes {
        ensure_exec_takes_files(&key_file);
        resolve_sibling_icon(&key_file, desktop_path);
    }
    if DesktopAppInfo::from_keyfile(&key_file).is_none() {
        return Err(not_started(
            "the program specified in Exec was not found".to_owned(),
        ));
    }
    Ok((key_file, display_name))
}

/// 当 `.desktop` 里的 `Exec` 写着相对名（例如解压目录里的 `blender` 或 `./blender`）时，
/// 检查 `.desktop` 同目录是否存在可执行文件，存在则改写成绝对路径（同步修正相对 `TryExec`）。
fn resolve_sibling_exec(
    key_file: &glib::KeyFile,
    desktop_path: &Path,
    preserve_file_codes: bool,
    set_default_working_dir: bool,
) -> bool {
    let Some(parent) = desktop_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return false;
    };
    let Ok(exec) = key_file.string(DESKTOP_ENTRY, "Exec") else {
        return false;
    };
    let Ok(arguments) = split_command_line(&exec) else {
        return false;
    };
    let Some((program, rest)) = arguments.split_first() else {
        return false;
    };
    if Path::new(program).is_absolute() {
        return false;
    }
    let sibling = parent.join(program);
    let is_exec = std::fs::metadata(&sibling).is_ok_and(|metadata| metadata.is_file())
        && rustix::fs::access(&sibling, rustix::fs::Access::EXEC_OK).is_ok();
    if !is_exec {
        return false;
    }
    let mut rebuilt = vec![command_argument(&sibling.to_string_lossy())];
    for argument in rest {
        // 无目标文件直接启动快捷方式时，文件/URL 字段码按 Desktop Entry 规范省略。
        if !preserve_file_codes && matches!(argument.as_str(), "%f" | "%F" | "%u" | "%U") {
            continue;
        }
        // 保留原始字段码（例如 `%f`、`%F`、`%u`、`%U`），避免被 `command_argument` 转义成 `%%f`。
        if matches!(argument.as_str(), "%f" | "%F" | "%u" | "%U") {
            rebuilt.push(argument.clone());
        } else {
            rebuilt.push(command_argument(argument));
        }
    }
    key_file.set_string(DESKTOP_ENTRY, "Exec", &rebuilt.join(" "));
    if let Ok(try_exec) = key_file.string(DESKTOP_ENTRY, "TryExec") {
        let try_exec_path = Path::new(try_exec.as_str());
        if !try_exec_path.is_absolute() {
            let sibling_try = parent.join(try_exec_path);
            if std::fs::metadata(&sibling_try).is_ok_and(|metadata| metadata.is_file())
                && rustix::fs::access(&sibling_try, rustix::fs::Access::EXEC_OK).is_ok()
            {
                key_file.set_string(DESKTOP_ENTRY, "TryExec", &sibling_try.to_string_lossy());
            }
        }
    }
    if set_default_working_dir && key_file.string(DESKTOP_ENTRY, "Path").is_err() {
        key_file.set_string(DESKTOP_ENTRY, "Path", &parent.to_string_lossy());
    }
    true
}

/// 打开文件或注册为默认程序时，若 `.desktop` 的 `Exec` 没写文件字段码，则补上 `%F` 以接收文件列表。
fn ensure_exec_takes_files(key_file: &glib::KeyFile) {
    let Ok(exec) = key_file.string(DESKTOP_ENTRY, "Exec") else {
        return;
    };
    if !takes_files(&exec) {
        key_file.set_string(DESKTOP_ENTRY, "Exec", &format!("{exec} %F"));
    }
}

/// 便携目录里的 `.desktop` 常写 `Icon=blender` 且同目录自带 `blender.svg`/`blender.png`；
/// 解析成绝对路径后，注册到用户应用目录也能直接显示正确图标。
fn resolve_sibling_icon(key_file: &glib::KeyFile, desktop_path: &Path) {
    let Some(parent) = desktop_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return;
    };
    let Ok(icon) = key_file.string(DESKTOP_ENTRY, "Icon") else {
        return;
    };
    let icon = icon.trim();
    if icon.is_empty() || Path::new(icon).is_absolute() {
        return;
    }
    // 同目录里常同时存在与图标同名的可执行文件（如 `blender` 与 `blender.svg`）：
    // 只匹配带图标后缀的文件，避免误把二进制本身当成图标。
    let has_icon_extension = Path::new(icon).extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("svg")
            || extension.eq_ignore_ascii_case("png")
            || extension.eq_ignore_ascii_case("xpm")
    });
    let candidates = if has_icon_extension {
        vec![parent.join(icon)]
    } else {
        vec![
            parent.join(format!("{icon}.svg")),
            parent.join(format!("{icon}.png")),
            parent.join(format!("{icon}.xpm")),
        ]
    };
    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        key_file.set_string(DESKTOP_ENTRY, "Icon", &found.to_string_lossy());
    }
}

/// 用 `mime_type` 的默认程序打开 `path`。
pub async fn open_path(
    path: impl AsRef<Path>,
    mime_type: &str,
    terminal: &TerminalChoice,
) -> Result<(), OpenError> {
    let path = path.as_ref().to_path_buf();
    let mime_type = mime_type.to_owned();
    let terminal = terminal.clone();
    run_on_gio_thread(move |_| async move {
        let app = gio::AppInfo::default_for_type(&mime_type, false)
            .and_then(|app| app.downcast::<DesktopAppInfo>().ok())
            .ok_or_else(|| OpenError::NoDefaultApplication {
                path: path.clone(),
                mime_type,
            })?;
        Program::Installed(app).start(&[path], &terminal)
    })
    .await?
}

/// 交给同一个默认程序的一组文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultOpening {
    pub desktop_id: String,
    pub paths: Vec<PathBuf>,
    /// 会开几个窗口：程序一次只收一个文件时 GIO 每个文件起一个进程。
    pub windows: usize,
}

/// 一批文件按各自类型的默认程序分好的组：同一个程序的文件一次交给它（看图程序一个窗口里
/// 翻全部图片，而不是一张图一个窗口）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultOpenings {
    pub by_application: Vec<DefaultOpening>,
    /// 类型没有默认程序的。
    pub without_default: Vec<PathBuf>,
}

impl DefaultOpenings {
    pub fn windows(&self) -> usize {
        self.by_application
            .iter()
            .map(|opening| opening.windows)
            .sum()
    }
}

/// `files` 是路径和它的类型。
pub async fn default_openings(files: Vec<(PathBuf, String)>) -> Result<DefaultOpenings, OpenError> {
    let openings = run_on_gio_thread(move |_| async move {
        // 类型 → 默认程序和它是不是一个文件一个进程；同类型的文件只问一次。
        let mut defaults = HashMap::<String, Option<(String, bool)>>::new();
        let mut openings = DefaultOpenings::default();
        for (path, mime_type) in files {
            let default = defaults.entry(mime_type).or_insert_with_key(|mime_type| {
                let app = gio::AppInfo::default_for_type(mime_type, false)?;
                let one_per_file = app
                    .commandline()
                    .is_some_and(|exec| one_file_per_process(&exec.to_string_lossy()));
                Some((app.id()?.into(), one_per_file))
            });
            let Some((desktop_id, one_per_file)) = default.clone() else {
                openings.without_default.push(path);
                continue;
            };
            match openings
                .by_application
                .iter_mut()
                .find(|opening| opening.desktop_id == desktop_id)
            {
                Some(opening) => {
                    opening.paths.push(path);
                    opening.windows += usize::from(one_per_file);
                }
                None => openings.by_application.push(DefaultOpening {
                    desktop_id,
                    paths: vec![path],
                    windows: 1,
                }),
            }
        }
        openings
    })
    .await?;
    Ok(openings)
}

/// 用 `launch` 打开 `paths`。`default_for` 有值时先把它设为这种类型的默认程序（命令由 GIO 存成
/// `userapp-*.desktop`）；设默认失败照样打开，打开成功后再报 `DefaultNotSaved`。
pub async fn open_paths_with(
    paths: Vec<PathBuf>,
    launch: ApplicationLaunch,
    default_for: Option<String>,
    terminal: &TerminalChoice,
) -> Result<(), OpenError> {
    let terminal = terminal.clone();
    run_on_gio_thread(move |_| async move {
        let (program, default_not_saved) = match default_for {
            Some(mime_type) => Program::saved_as_default(launch, &mime_type)?,
            None => (Program::of(launch)?, None),
        };
        program.start(&paths, &terminal)?;
        default_not_saved.map_or(Ok(()), Err)
    })
    .await?
}

enum Program {
    Installed(DesktopAppInfo),
    PortableDesktop {
        key_file: glib::KeyFile,
        display_name: String,
    },
    Command {
        command_line: String,
        host: CommandHost,
    },
}

impl Program {
    fn of(launch: ApplicationLaunch) -> Result<Self, OpenError> {
        Ok(match launch {
            ApplicationLaunch::Installed(desktop_id) => Self::Installed(installed(&desktop_id)?),
            ApplicationLaunch::DesktopFile { path, host } => Self::portable_desktop(&path, host)?,
            ApplicationLaunch::Command { command_line, host } => {
                if let Some(desktop_path) = single_local_desktop_file(&command_line) {
                    Self::portable_desktop(&desktop_path, host)?
                } else {
                    Self::Command { command_line, host }
                }
            }
        })
    }

    fn portable_desktop(desktop_path: &Path, host: CommandHost) -> Result<Self, OpenError> {
        let (key_file, display_name) = load_portable_desktop_keyfile(desktop_path, true, false)?;
        if host == CommandHost::Terminal {
            key_file.set_boolean(DESKTOP_ENTRY, "Terminal", true);
        }
        Ok(Self::PortableDesktop {
            key_file,
            display_name,
        })
    }

    /// 设默认之后的命令已经是 GIO 存下的程序文件，和装了的程序一样起（要终端的套上选的终端）；
    /// 本地便携 `.desktop` 则补齐绝对路径和图标后注册到 `$XDG_DATA_HOME/applications/`。
    fn saved_as_default(
        launch: ApplicationLaunch,
        mime_type: &str,
    ) -> Result<(Self, Option<OpenError>), OpenError> {
        match launch {
            ApplicationLaunch::DesktopFile { path, host } => {
                Self::register_portable_desktop(&path, host, mime_type)
            }
            ApplicationLaunch::Command { command_line, host } => {
                if let Some(desktop_path) = single_local_desktop_file(&command_line) {
                    return Self::register_portable_desktop(&desktop_path, host, mime_type);
                }
                let flags = match host {
                    CommandHost::Direct => gio::AppInfoCreateFlags::NONE,
                    CommandHost::Terminal => gio::AppInfoCreateFlags::NEEDS_TERMINAL,
                };
                let app = command_program(&command_line, flags)?;
                Ok(finish_saved_default(
                    app,
                    mime_type,
                    Self::Command { command_line, host },
                ))
            }
            ApplicationLaunch::Installed(desktop_id) => {
                let app = installed(&desktop_id)?;
                Ok(finish_saved_default(
                    app.clone(),
                    mime_type,
                    Self::Installed(app),
                ))
            }
        }
    }

    fn register_portable_desktop(
        desktop_path: &Path,
        host: CommandHost,
        mime_type: &str,
    ) -> Result<(Self, Option<OpenError>), OpenError> {
        let (key_file, display_name) = load_portable_desktop_keyfile(desktop_path, true, false)?;
        if host == CommandHost::Terminal {
            key_file.set_boolean(DESKTOP_ENTRY, "Terminal", true);
        }
        match save_and_set_default_portable_desktop(desktop_path, &key_file, host, mime_type) {
            Ok(saved) => Ok((Self::Installed(saved), None)),
            Err(reason) => Ok((
                Self::PortableDesktop {
                    key_file,
                    display_name: display_name.clone(),
                },
                Some(OpenError::DefaultNotSaved {
                    application: display_name,
                    mime_type: mime_type.to_owned(),
                    reason,
                }),
            )),
        }
    }

    fn start(self, paths: &[PathBuf], terminal: &TerminalChoice) -> Result<(), OpenError> {
        let app = match self {
            Self::Installed(app) if app.boolean("Terminal") => {
                in_terminal(&app, &terminal_prefix(app.name().as_str(), terminal)?)?
            }
            Self::Installed(app) => app,
            Self::PortableDesktop {
                key_file,
                display_name,
            } => {
                let not_started = |reason: String| OpenError::Launch {
                    application: display_name.clone(),
                    reason,
                };
                if key_file.boolean(DESKTOP_ENTRY, "Terminal").unwrap_or(false) {
                    let prefix = terminal_prefix(&display_name, terminal)?;
                    let exec = key_file
                        .string(DESKTOP_ENTRY, "Exec")
                        .map_err(|error| not_started(error.message().to_owned()))?;
                    key_file.set_string(DESKTOP_ENTRY, "Exec", &format!("{prefix} {exec}"));
                    key_file.set_boolean(DESKTOP_ENTRY, "Terminal", false);
                }
                DesktopAppInfo::from_keyfile(&key_file)
                    .ok_or_else(|| not_started("the desktop entry is not usable".to_owned()))?
            }
            Self::Command {
                command_line,
                host: CommandHost::Direct,
            } => command_program(&command_line, gio::AppInfoCreateFlags::NONE)?,
            Self::Command {
                command_line,
                host: CommandHost::Terminal,
            } => {
                let prefix = terminal_prefix(&command_line, terminal)?;
                command_program(
                    &format!("{prefix} {command_line}"),
                    gio::AppInfoCreateFlags::NONE,
                )?
            }
        };
        launch(&app, paths)
    }
}

fn finish_saved_default(
    app: DesktopAppInfo,
    mime_type: &str,
    fallback: Program,
) -> (Program, Option<OpenError>) {
    match app.set_as_default_for_type(mime_type) {
        Ok(()) => {
            // 命令刚被存成文件，内存里的这份没有键（问 `Terminal` 会出错）：从文件重新读。
            let saved = app
                .filename()
                .and_then(DesktopAppInfo::from_filename)
                .unwrap_or(app);
            (Program::Installed(saved), None)
        }
        Err(error) => (
            fallback,
            Some(OpenError::DefaultNotSaved {
                application: app.name().into(),
                mime_type: mime_type.to_owned(),
                reason: error.message().to_owned(),
            }),
        ),
    }
}

/// 命令只包含一个指向现有本地 `.desktop` 文件的路径时，按便携应用快捷方式处理。
fn single_local_desktop_file(command_line: &str) -> Option<PathBuf> {
    let arguments = split_command_line(command_line).ok()?;
    if arguments.len() != 1 {
        return None;
    }
    let path = Path::new(&arguments[0]);
    let is_desktop = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("desktop"));
    (is_desktop && path.is_file()).then(|| path.to_path_buf())
}

/// 将便携 `.desktop` 文件注册到 `$XDG_DATA_HOME/applications/` 并设为 `mime_type` 的默认应用。
/// 若源文件已在用户应用目录内且无需改写终端设置，则直接关联原文件，不重复拷贝。
fn save_and_set_default_portable_desktop(
    source_path: &Path,
    key_file: &glib::KeyFile,
    host: CommandHost,
    mime_type: &str,
) -> Result<DesktopAppInfo, String> {
    let applications_dir = glib::user_data_dir().join("applications");
    if host == CommandHost::Direct && is_directly_in_directory(source_path, &applications_dir) {
        if let Some(existing) = DesktopAppInfo::from_filename(source_path) {
            existing
                .set_as_default_for_type(mime_type)
                .map_err(|error| error.message().to_owned())?;
            return Ok(existing);
        }
    }

    std::fs::create_dir_all(&applications_dir).map_err(|error| error.to_string())?;
    let target_path = choose_registered_desktop_path(&applications_dir, source_path, key_file);
    merge_mime_types(key_file, &target_path, mime_type);
    key_file
        .save_to_file(&target_path)
        .map_err(|error| error.message().to_owned())?;
    let saved = DesktopAppInfo::from_filename(&target_path)
        .ok_or_else(|| "the registered desktop entry is not usable".to_owned())?;
    saved
        .set_as_default_for_type(mime_type)
        .map_err(|error| error.message().to_owned())?;
    Ok(saved)
}

fn is_directly_in_directory(path: &Path, directory: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if parent == directory {
        return true;
    }
    matches!(
        (std::fs::canonicalize(parent), std::fs::canonicalize(directory)),
        (Ok(parent), Ok(directory)) if parent == directory
    )
}

/// 为便携 `.desktop` 选择注册文件名：优先用原文件名（如 `blender.desktop`）；若已存在且指向
/// 同一可执行程序则复用并合并 MIME，若指向别的程序则追加数字后缀避免覆盖。
fn choose_registered_desktop_path(
    applications_dir: &Path,
    source_path: &Path,
    key_file: &glib::KeyFile,
) -> PathBuf {
    let raw_stem = source_path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sanitized: String = raw_stem
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        })
        .collect();
    let stem = sanitized.trim_start_matches('.');
    let stem = if stem.is_empty() {
        "portable-app"
    } else {
        stem
    };
    let desired_program = exec_program(key_file);

    for suffix in 0usize..1000 {
        let file_name = if suffix == 0 {
            format!("{stem}.desktop")
        } else {
            format!("{stem}-{suffix}.desktop")
        };
        let candidate = applications_dir.join(file_name);
        if !candidate.exists() {
            return candidate;
        }
        let existing = glib::KeyFile::new();
        if desired_program.is_some()
            && existing
                .load_from_file(&candidate, glib::KeyFileFlags::NONE)
                .is_ok()
            && exec_program(&existing) == desired_program
        {
            return candidate;
        }
    }
    applications_dir.join(format!("{stem}-portable.desktop"))
}

fn exec_program(key_file: &glib::KeyFile) -> Option<String> {
    let exec = key_file.string(DESKTOP_ENTRY, "Exec").ok()?;
    split_command_line(&exec).ok()?.into_iter().next()
}

/// 将新关联的 `mime_type`（以及同路径旧注册文件里已有的类型）合并进 `MimeType` 键，去重保序。
fn merge_mime_types(key_file: &glib::KeyFile, target_path: &Path, mime_type: &str) {
    let mut mime_types = Vec::<String>::new();
    let mut push_unique = |item: &str| {
        let trimmed = item.trim();
        if !trimmed.is_empty() && !mime_types.iter().any(|existing| existing == trimmed) {
            mime_types.push(trimmed.to_owned());
        }
    };
    if target_path.is_file() {
        let existing = glib::KeyFile::new();
        if existing
            .load_from_file(target_path, glib::KeyFileFlags::NONE)
            .is_ok()
        {
            if let Ok(list) = existing.string_list(DESKTOP_ENTRY, "MimeType") {
                for item in &list {
                    push_unique(item.as_str());
                }
            }
        }
    }
    if let Ok(list) = key_file.string_list(DESKTOP_ENTRY, "MimeType") {
        for item in &list {
            push_unique(item.as_str());
        }
    }
    push_unique(mime_type);
    let formatted = format!("{};", mime_types.join(";"));
    key_file.set_value(DESKTOP_ENTRY, "MimeType", &formatted);
}

fn installed(desktop_id: &str) -> Result<DesktopAppInfo, OpenError> {
    DesktopAppInfo::new(desktop_id).ok_or_else(|| OpenError::ApplicationUnavailable {
        desktop_id: desktop_id.to_owned(),
    })
}

/// 用户输入的命令做成的程序（`Exec` 写法，不经 shell）。没写文件字段码（`%f` `%F` `%u` `%U`）时
/// 文件一次全加在最后（`%F`），写了就照它写的。不用 GIO 的 `create_from_commandline`：它不管写没写
/// 都再补一个 `%f`，没写时选几个文件就起几个进程、在终端里跑就开几个终端窗口（2026-12-07 B-020），
/// 写了 `%f` 时又变成一个进程拿两个文件。
fn command_program(
    command_line: &str,
    flags: gio::AppInfoCreateFlags,
) -> Result<DesktopAppInfo, OpenError> {
    let invalid = |reason: String| OpenError::InvalidCommand {
        command_line: command_line.to_owned(),
        reason,
    };
    let arguments = split_command_line(command_line).map_err(|error| invalid(error.to_string()))?;
    let program = arguments
        .first()
        .ok_or_else(|| invalid("the command is empty".to_owned()))?;
    let exec = if takes_files(command_line) {
        command_line.to_owned()
    } else {
        format!("{command_line} %F")
    };
    let key_file = glib::KeyFile::new();
    key_file.set_string(DESKTOP_ENTRY, "Type", "Application");
    // 和 GIO 给命令起的名字一样取程序的文件名：设成默认后打开方式里显示的就是它。
    let name = Path::new(program).file_name().map_or_else(
        || program.clone(),
        |name| name.to_string_lossy().into_owned(),
    );
    key_file.set_string(DESKTOP_ENTRY, "Name", &name);
    key_file.set_string(DESKTOP_ENTRY, "Exec", &exec);
    key_file.set_boolean(DESKTOP_ENTRY, "NoDisplay", true);
    if flags.contains(gio::AppInfoCreateFlags::NEEDS_TERMINAL) {
        key_file.set_boolean(DESKTOP_ENTRY, "Terminal", true);
    }
    // GLib 认不出 `Exec` 的程序（不在 PATH 里、没有执行权限）时不给建程序。
    DesktopAppInfo::from_keyfile(&key_file)
        .ok_or_else(|| invalid(format!("{program} was not found")))
}

/// `Exec` 里接文件的字段码（`f` `F` `u` `U`）；`%%` 是字面的 `%`。
fn file_field_codes(command_line: &str) -> impl Iterator<Item = char> + '_ {
    let mut characters = command_line.chars();
    std::iter::from_fn(move || {
        while let Some(character) = characters.next() {
            // 每个 `%` 连着后面一个字是一个码：`%%f` 是字面的 `%` 加 `f`。
            if character == '%' {
                if let Some(code @ ('f' | 'F' | 'u' | 'U')) = characters.next() {
                    return Some(code);
                }
            }
        }
        None
    })
}

fn takes_files(command_line: &str) -> bool {
    file_field_codes(command_line).next().is_some()
}

/// 只有单数的文件字段码（`%f` `%u`）：GIO 每个文件起一个进程。
fn one_file_per_process(exec: &str) -> bool {
    let codes = file_field_codes(exec).collect::<Vec<_>>();
    codes.iter().any(char::is_ascii_lowercase) && !codes.iter().any(char::is_ascii_uppercase)
}

/// 选的终端里运行命令的前缀（`Exec` 写法）；找不到能用的终端时报给 `application`。
fn terminal_prefix(application: &str, terminal: &TerminalChoice) -> Result<String, OpenError> {
    terminal_launcher_now(terminal)
        .map(|launcher| launcher.exec_prefix())
        .ok_or_else(|| OpenError::TerminalUnavailable {
            application: application.to_owned(),
            terminal: terminal.clone(),
        })
}

/// `Terminal=true` 的程序：照它的 desktop 文件起，只在 `Exec` 前面套上选的终端（GIO 自己挑终端时
/// 只认一份写死的名单）。`Path=`、`%c` 这些照旧由 GIO 处理。
fn in_terminal(app: &DesktopAppInfo, prefix: &str) -> Result<DesktopAppInfo, OpenError> {
    let not_started = |reason: String| OpenError::Launch {
        application: app.name().into(),
        reason,
    };
    let filename = app
        .filename()
        .ok_or_else(|| not_started("the program has no desktop file".to_owned()))?;
    let key_file = glib::KeyFile::new();
    key_file
        .load_from_file(&filename, glib::KeyFileFlags::KEEP_TRANSLATIONS)
        .map_err(|error| not_started(error.message().to_owned()))?;
    let exec = key_file
        .string(DESKTOP_ENTRY, "Exec")
        .map_err(|error| not_started(error.message().to_owned()))?;
    key_file.set_string(DESKTOP_ENTRY, "Exec", &format!("{prefix} {exec}"));
    key_file.set_boolean(DESKTOP_ENTRY, "Terminal", false);
    DesktopAppInfo::from_keyfile(&key_file)
        .ok_or_else(|| not_started("the program's desktop file is not usable".to_owned()))
}

/// 起的程序和 Bennu 所在的终端断开标准输入输出：vim 这类程序不能抢走启动 Bennu 的那个终端。
fn launch(app: &DesktopAppInfo, paths: &[PathBuf]) -> Result<(), OpenError> {
    let not_started = |reason: String| OpenError::Launch {
        application: app.name().into(),
        reason,
    };
    let uris = paths
        .iter()
        .map(|path| gio::File::for_path(path).uri())
        .collect::<Vec<_>>();
    let uris = uris.iter().map(|uri| uri.as_str()).collect::<Vec<_>>();
    let input = File::open("/dev/null").map_err(|error| not_started(error.to_string()))?;
    let output = OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .map_err(|error| not_started(error.to_string()))?;
    app.launch_uris_as_manager_with_fds(
        &uris,
        None::<&gio::AppLaunchContext>,
        glib::SpawnFlags::SEARCH_PATH,
        None,
        None,
        Some(&input),
        Some(&output),
        Some(&output),
    )
    .map_err(|error| not_started(error.message().to_owned()))
}

/// 把一个参数写进 `ApplicationLaunch::Command` 的命令里（`Exec` 的写法）：按需加引号，字面的 `%`
/// 写成 `%%`（GIO 先展开字段码再切参数）。
pub fn command_argument(argument: &str) -> String {
    let escaped = argument.replace('%', "%%");
    let plain = !escaped.is_empty()
        && escaped
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./=:@%+,".contains(&byte));
    if plain {
        escaped
    } else {
        glib::shell_quote(&escaped).to_string_lossy().into_owned()
    }
}

/// 打开方式只列能接文件或网址的程序。
fn opens_files(app: &gio::AppInfo) -> bool {
    app.supports_files() || app.supports_uris()
}

fn application(app: &gio::AppInfo, languages: &[&str]) -> Option<Application> {
    Some(Application {
        desktop_id: app.id()?.into(),
        name: application_name(app, languages),
        icon: app.icon().and_then(|icon| application_icon(&icon)),
    })
}

fn application_icon(icon: &gio::Icon) -> Option<ApplicationIcon> {
    if let Some(themed) = icon.downcast_ref::<gio::ThemedIcon>() {
        return themed
            .names()
            .first()
            .map(|name| ApplicationIcon::Named(name.to_string()));
    }
    icon.downcast_ref::<gio::FileIcon>()?
        .file()
        .path()
        .map(ApplicationIcon::File)
}

/// 图标文件：名字在 `theme`（用户选的图标主题，没有就是 hicolor）里按 Icon Theme 规范找最接近
/// `size` 像素的，找不到为 None。要读主题目录，在阻塞线程上调。
pub fn application_icon_file(
    icon: &ApplicationIcon,
    theme: Option<&str>,
    size: u16,
) -> Option<PathBuf> {
    match icon {
        ApplicationIcon::File(path) => Some(path.clone()),
        ApplicationIcon::Named(name) => freedesktop_icons::lookup(name)
            .with_theme(theme.unwrap_or(FALLBACK_ICON_THEME))
            .with_size(size)
            .find(),
    }
}

/// 界面语言可以和进程的语言不一样：按 `languages` 读 `Name[语言]`，读不到用 GIO 给的名字。
pub(crate) fn application_name(app: &gio::AppInfo, languages: &[&str]) -> String {
    languages
        .first()
        .and_then(|language| {
            let filename = app.downcast_ref::<DesktopAppInfo>()?.filename()?;
            let text = std::fs::read_to_string(filename).ok()?;
            DesktopFile::parse(&text)
                .ok()?
                .localized(DESKTOP_ENTRY, "Name", Some(language))
        })
        .unwrap_or_else(|| app.name().into())
}

#[cfg(test)]
#[path = "applications_tests.rs"]
mod tests;
