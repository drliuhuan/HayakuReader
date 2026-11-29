use crate::storage::{EXTENSIONS, read_json, write_json};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{self, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;
use winreg::{RegKey, enums::HKEY_CURRENT_USER};

pub const REPO: &str = "https://github.com/drliuhuan/HayakuReader";
const RELEASE_API: &str = "https://api.github.com/repos/drliuhuan/HayakuReader/releases/latest";
const PROG_ID: &str = "HayakuReader.Document";
const CAPABILITIES: &str = r"Software\HayakuReader\Capabilities";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub enum Restart {
    Installed,
    Update { executable: PathBuf },
}

#[derive(Clone, Debug)]
pub struct InstallationStatus {
    pub installed: bool,
    pub installation_exists: bool,
    pub path: PathBuf,
    pub associations: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Release {
    pub tag_name: String,
    pub assets: Vec<Asset>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Asset {
    pub name: String,
    pub browser_download_url: String,
    pub digest: Option<String>,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct DownloadProgress {
    pub downloaded: u64,
    pub total: u64,
    pub bytes_per_second: u64,
}

pub fn installed_path() -> io::Result<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA").ok_or(io::ErrorKind::NotFound)?;
    Ok(PathBuf::from(local)
        .join("Programs")
        .join("HayakuReader")
        .join("HayakuReader.exe"))
}

pub fn installed() -> bool {
    installed_path().is_ok_and(|target| {
        target
            .canonicalize()
            .ok()
            .zip(
                std::env::current_exe()
                    .ok()
                    .and_then(|path| path.canonicalize().ok()),
            )
            .is_some_and(|(target, current)| target == current)
    })
}

fn copy_binary(source: &Path, target: &Path) -> io::Result<()> {
    let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(&mut fs::File::open(source)?, &mut temp)?;
    temp.as_file().sync_all()?;
    temp.persist(target)?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PreId {
    Numeric(u64),
    AlphaNum(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Vec<PreId>,
}

impl Ord for ParsedVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(
                || match (self.prerelease.is_empty(), other.prerelease.is_empty()) {
                    (true, true) => std::cmp::Ordering::Equal,
                    (true, false) => std::cmp::Ordering::Greater,
                    (false, true) => std::cmp::Ordering::Less,
                    (false, false) => self.prerelease.cmp(&other.prerelease),
                },
            )
    }
}

impl PartialOrd for ParsedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_version(version: &str) -> Option<ParsedVersion> {
    let without_v = version.trim().trim_start_matches(['v', 'V']);
    let without_build = without_v.split('+').next()?;
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let mut prerelease = Vec::new();
    if let Some(pre_str) = pre {
        if pre_str.is_empty() {
            return None;
        }
        for seg in pre_str.split('.') {
            if seg.is_empty() {
                return None;
            }
            if seg.bytes().all(|b| b.is_ascii_digit()) {
                prerelease.push(PreId::Numeric(seg.parse().ok()?));
            } else {
                prerelease.push(PreId::AlphaNum(seg.to_ascii_lowercase()));
            }
        }
    }
    Some(ParsedVersion {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn is_newer_version(candidate: &str, current: &str) -> bool {
    parse_version(candidate)
        .zip(parse_version(current))
        .is_some_and(|(cand, cur)| cand > cur)
}

fn is_alpha_version(version: &str) -> bool {
    parse_version(version).is_some_and(|parsed| {
        parsed.prerelease.iter().any(|segment| {
            matches!(segment, PreId::AlphaNum(id) if id == "alpha" || id.starts_with("alpha"))
        })
    })
}

fn should_trigger_manual_update(candidate: &str, previous: &str, binary_changed: bool) -> bool {
    is_alpha_version(candidate)
        || is_newer_version(candidate, previous)
        || (binary_changed
            && (previous.is_empty()
                || parse_version(candidate)
                    .zip(parse_version(previous))
                    .is_some_and(|(candidate, previous)| candidate == previous)))
}

fn installed_command(
    target: &Path,
    paths: impl IntoIterator<Item = std::ffi::OsString>,
    wait_for_lock: bool,
) -> io::Result<Command> {
    let mut command = Command::new(target);
    command.current_dir(target.parent().ok_or(io::ErrorKind::InvalidInput)?);
    if wait_for_lock {
        command.arg("--relaunch");
    }
    command.args(paths);
    Ok(command)
}

pub fn record_version(app_data: &Path) -> io::Result<()> {
    if installed() {
        write_json(&app_data.join("installed-version.json"), &VERSION)?;
    }
    Ok(())
}

pub fn cleanup_updates(data: &Path) {
    let Ok(entries) = fs::read_dir(data) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.starts_with("update-") && name.ends_with(".exe")
            })
        {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn check_manual_update(
    data: &Path,
    paths: impl IntoIterator<Item = std::ffi::OsString>,
) -> io::Result<bool> {
    if installed() {
        return Ok(false);
    }
    let target = installed_path()?;
    if !target.is_file() {
        return Ok(false);
    }
    let source = std::env::current_exe()?;
    let binary_changed =
        crate::storage::file_digest(&source)? != crate::storage::file_digest(&target)?;
    let previous: String = read_json(&data.join("installed-version.json")).unwrap_or_default();
    if !should_trigger_manual_update(VERSION, &previous, binary_changed) {
        installed_command(&target, paths, false)?.spawn()?;
        return Ok(true);
    }
    let same_version_rebuild = binary_changed
        && parse_version(VERSION)
            .zip(parse_version(&previous))
            .is_some_and(|(candidate, previous)| candidate == previous);
    let description = if same_version_rebuild {
        format!("检测到版本号同为 {VERSION}，但 EXE 文件的 SHA-256 不同。\n\n是否关闭旧实例，替换用户目录中的副本，并启动更新后的 HayakuReader？")
    } else {
        format!(
            "是否将用户目录中的 HayakuReader 从 {} 更新为 {VERSION}？\n\n确认后将关闭旧实例，替换并启动用户目录中的副本。",
            if previous.is_empty() { "未知版本" } else { &previous }
        )
    };
    let accepted = (is_alpha_version(VERSION) && !same_version_rebuild)
        || rfd::MessageDialog::new()
            .set_title("HayakuReader")
            .set_description(description)
            .set_buttons(rfd::MessageButtons::YesNo)
            .show()
            == rfd::MessageDialogResult::Yes;
    if accepted {
        let staging = data.join(format!("update-{}.exe", Uuid::new_v4()));
        copy_binary(&source, &staging)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(data.join("instance.lock"))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                fs::write(data.join("request-restart"), [])?;
            }
            Err(error) => return Err(error.into()),
        }
        drop(lock);
        Command::new(staging)
            .args(["--apply-update", VERSION])
            .args(paths)
            .spawn()?;
    }
    Ok(true)
}

fn association_defaults() -> Vec<String> {
    EXTENSIONS
        .iter()
        .filter(|extension| {
            !matches!(
                **extension,
                "html" | "htm" | "xhtml" | "xml" | "doc" | "docx" | "txt"
            )
        })
        .map(|extension| (*extension).to_owned())
        .collect()
}

fn associations(data: &Path) -> io::Result<Vec<String>> {
    let path = data.join("associations.json");
    if path.is_file() {
        read_json(&path)
    } else {
        Ok(association_defaults())
    }
}

fn remove_value(key: &RegKey, name: &str) -> io::Result<()> {
    match key.delete_value(name) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn register(data: &Path, selected: &[String]) -> io::Result<()> {
    let exe = installed_path()?;
    if !exe.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "HayakuReader is not installed",
        ));
    }
    let root = RegKey::predef(HKEY_CURRENT_USER);
    register_associations(&root, data, &exe, selected)?;
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHChangeNotify(
            event: i32,
            flags: u32,
            first: *const core::ffi::c_void,
            second: *const core::ffi::c_void,
        );
    }
    unsafe {
        SHChangeNotify(0x08000000, 0x1000, std::ptr::null(), std::ptr::null());
    }
    Ok(())
}

pub fn sync_installed_associations(data: &Path) -> io::Result<()> {
    if !installed() {
        return Ok(());
    }
    let exe = installed_path()?;
    if !exe.is_file() {
        return Ok(());
    }
    let recorded: Option<String> = read_json(&data.join("installed-version.json")).ok();
    let version_changed = recorded.as_deref() != Some(VERSION);
    let expected_pdf_icon = format!("\"{}\",-101", exe.display());
    let pdf_icon_matches = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Classes\HayakuReader.pdf\DefaultIcon")
        .and_then(|key| key.get_value::<String, _>(""))
        .is_ok_and(|val| val == expected_pdf_icon);
    if version_changed || !pdf_icon_matches {
        let selected = associations(data)?;
        register(data, &selected)?;
    }
    Ok(())
}

fn run_shortcut_script(target: &Path, explicit_links: Option<&[&Path]>) -> io::Result<()> {
    let workdir = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let script = r#"
$ErrorActionPreference = 'Stop'
$shell = New-Object -ComObject WScript.Shell
$paths = if ($env:HAYAKU_LINKS) {
    $env:HAYAKU_LINKS -split "`n" | Where-Object { $_ }
} else {
    $folders = @([Environment]::GetFolderPath('Desktop'), [Environment]::GetFolderPath('Programs'))
    foreach ($folder in $folders) {
        if ($folder) { Join-Path $folder 'HayakuReader.lnk' }
    }
}
foreach ($linkPath in $paths) {
    $parent = Split-Path -Parent $linkPath
    if ($parent) { New-Item -ItemType Directory -Force -Path $parent | Out-Null }
    $shortcut = $shell.CreateShortcut($linkPath)
    $shortcut.TargetPath = $env:HAYAKU_EXE
    $shortcut.WorkingDirectory = $env:HAYAKU_WORKDIR
    $shortcut.IconLocation = "$env:HAYAKU_EXE,0"
    $shortcut.Description = 'HayakuReader'
    $shortcut.Save()
}
"#;
    let mut command = Command::new("powershell.exe");
    command
        .creation_flags(0x08000000)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .env("HAYAKU_EXE", target)
        .env("HAYAKU_WORKDIR", workdir);
    if let Some(links) = explicit_links {
        let joined = links
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("\n");
        command.env("HAYAKU_LINKS", joined);
    } else {
        command.env_remove("HAYAKU_LINKS");
    }
    let status = command.status()?;
    if !status.success() {
        return Err(io::Error::other("Could not create Windows shortcuts"));
    }
    Ok(())
}

pub fn create_shortcuts(target: &Path) -> io::Result<()> {
    run_shortcut_script(target, None)
}

fn prog_id_for_extension(extension: &str) -> String {
    format!("HayakuReader.{extension}")
}

fn icon_resource_id(extension: &str) -> i32 {
    match extension {
        "pdf" => 101,
        "epub" => 102,
        "txt" => 103,
        "azw3" => 104,
        "azw" => 105,
        "mobi" => 106,
        "doc" => 107,
        "docx" => 108,
        "md" => 109,
        "markdown" => 110,
        "html" => 111,
        "htm" => 112,
        "xhtml" => 113,
        "xml" => 114,
        _ => 1,
    }
}

fn register_associations(
    root: &RegKey,
    data: &Path,
    exe: &Path,
    selected: &[String],
) -> io::Result<()> {
    let command = format!("\"{}\" \"%1\"", exe.display());
    let (legacy_prog, _) = root.create_subkey(format!(r"Software\Classes\{PROG_ID}"))?;
    legacy_prog.set_value("", &"HayakuReader document")?;
    legacy_prog
        .create_subkey(r"shell\open\command")?
        .0
        .set_value("", &command)?;
    legacy_prog
        .create_subkey("DefaultIcon")?
        .0
        .set_value("", &format!("\"{}\",0", exe.display()))?;
    let (registered, _) = root.create_subkey(r"Software\RegisteredApplications")?;
    registered.set_value("HayakuReader", &CAPABILITIES)?;
    let (capabilities, _) = root.create_subkey(CAPABILITIES)?;
    capabilities.set_value("ApplicationName", &"HayakuReader")?;
    capabilities.set_value("ApplicationDescription", &"Local document reader")?;
    let (types, _) = capabilities.create_subkey("FileAssociations")?;
    let previous_file = data.join("previous-associations.json");
    let mut previous: std::collections::BTreeMap<String, Option<String>> =
        read_json(&previous_file)?;
    for extension in EXTENSIONS {
        let prog_id = prog_id_for_extension(extension);
        let icon_id = icon_resource_id(extension);
        let (prog, _) = root.create_subkey(format!(r"Software\Classes\{prog_id}"))?;
        prog.set_value(
            "",
            &format!("HayakuReader {} Document", extension.to_uppercase()),
        )?;
        prog.create_subkey(r"shell\open\command")?
            .0
            .set_value("", &command)?;
        prog.create_subkey("DefaultIcon")?
            .0
            .set_value("", &format!("\"{}\",-{}", exe.display(), icon_id))?;

        let dotted = format!(".{extension}");
        let (class, _) = root.create_subkey(format!(r"Software\Classes\{dotted}"))?;
        let (handlers, _) = class.create_subkey("OpenWithProgids")?;
        let current = class.get_value::<String, _>("").ok();
        if selected.iter().any(|value| value == extension) {
            types.set_value(&dotted, &prog_id)?;
            handlers.set_value(&prog_id, &"")?;
            let _ = remove_value(&handlers, PROG_ID);
            if current.as_deref() != Some(prog_id.as_str()) {
                if current.as_deref() != Some(PROG_ID) {
                    previous.insert(dotted.clone(), current);
                }
                class.set_value("", &prog_id)?;
            }
        } else {
            remove_value(&types, &dotted)?;
            remove_value(&handlers, &prog_id)?;
            remove_value(&handlers, PROG_ID)?;
            if current.as_deref() == Some(prog_id.as_str()) || current.as_deref() == Some(PROG_ID) {
                if let Some(Some(old)) = previous.remove(&dotted) {
                    class.set_value("", &old)?;
                } else {
                    remove_value(&class, "")?;
                }
            }
        }
    }
    write_json(&previous_file, &previous)?;
    write_json(&data.join("associations.json"), &selected)?;
    Ok(())
}

pub fn validate_external_url(raw: &str) -> Result<url::Url, &'static str> {
    let parsed = url::Url::parse(raw.trim()).map_err(|_| "链接格式无效")?;
    match parsed.scheme() {
        "http" | "https" if parsed.has_host() => Ok(parsed),
        "mailto" if !parsed.path().is_empty() => Ok(parsed),
        _ => Err("仅支持打开 http、https 或 mailto 外部链接"),
    }
}

pub fn open_external_url(raw: &str) -> Result<(), String> {
    let parsed = validate_external_url(raw).map_err(str::to_owned)?;
    shell_open(parsed.as_str())
}

pub fn shell_open(address: &str) -> Result<(), String> {
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            window: *const core::ffi::c_void,
            operation: *const u16,
            file: *const u16,
            parameters: *const u16,
            directory: *const u16,
            show: i32,
        ) -> isize;
    }
    let uri: Vec<u16> = address.encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null(),
            std::ptr::null(),
            uri.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
        )
    };
    if result <= 32 {
        return Err("无法在外部浏览器中打开链接".to_owned());
    }
    Ok(())
}

pub fn set_clipboard_text(text: &str) -> Result<(), String> {
    const GMEM_MOVEABLE: u32 = 0x0002;
    const CF_UNICODETEXT: u32 = 13;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd: *const core::ffi::c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(
            format: u32,
            mem: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn CloseClipboard() -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut core::ffi::c_void;
        fn GlobalLock(mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn GlobalUnlock(mem: *mut core::ffi::c_void) -> i32;
        fn GlobalFree(mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let byte_len = wide.len() * std::mem::size_of::<u16>();
    unsafe {
        let mut opened = false;
        for _ in 0..8 {
            if OpenClipboard(std::ptr::null()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(12));
        }
        if !opened {
            return Err("无法打开系统剪贴板".to_owned());
        }
        let result = (|| {
            if EmptyClipboard() == 0 {
                return Err("无法清空系统剪贴板".to_owned());
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hmem.is_null() {
                return Err("无法分配剪贴板内存".to_owned());
            }
            let ptr = GlobalLock(hmem).cast::<u16>();
            if ptr.is_null() {
                GlobalFree(hmem);
                return Err("无法锁定剪贴板内存".to_owned());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            GlobalUnlock(hmem);
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                GlobalFree(hmem);
                return Err("写入剪贴板文字失败".to_owned());
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

pub fn set_clipboard_png(png: &[u8]) -> Result<(), String> {
    const GMEM_MOVEABLE: u32 = 0x0002;
    const PNG_SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if png.is_empty() || !png.starts_with(PNG_SIG) {
        return Err("图像数据无效".to_owned());
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd: *const core::ffi::c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(
            format: u32,
            mem: *mut core::ffi::c_void,
        ) -> *mut core::ffi::c_void;
        fn CloseClipboard() -> i32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut core::ffi::c_void;
        fn GlobalLock(mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
        fn GlobalUnlock(mem: *mut core::ffi::c_void) -> i32;
        fn GlobalFree(mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    }
    let png_name: Vec<u16> = "PNG\0".encode_utf16().collect();
    unsafe {
        let png_fmt = RegisterClipboardFormatW(png_name.as_ptr());
        if png_fmt == 0 {
            return Err("无法注册剪贴板 PNG 格式".to_owned());
        }
        if OpenClipboard(std::ptr::null()) == 0 {
            return Err("无法打开系统剪贴板".to_owned());
        }
        let result = (|| {
            if EmptyClipboard() == 0 {
                return Err("无法清空系统剪贴板".to_owned());
            }
            let hmem = GlobalAlloc(GMEM_MOVEABLE, png.len());
            if hmem.is_null() {
                return Err("无法分配剪贴板内存".to_owned());
            }
            let ptr = GlobalLock(hmem).cast::<u8>();
            if ptr.is_null() {
                GlobalFree(hmem);
                return Err("无法锁定剪贴板内存".to_owned());
            }
            std::ptr::copy_nonoverlapping(png.as_ptr(), ptr, png.len());
            GlobalUnlock(hmem);
            if SetClipboardData(png_fmt, hmem).is_null() {
                GlobalFree(hmem);
                return Err("写入剪贴板图像失败".to_owned());
            }
            Ok(())
        })();
        CloseClipboard();
        result
    }
}

pub fn installation_status(data: &Path) -> io::Result<InstallationStatus> {
    let path = installed_path()?;
    Ok(InstallationStatus {
        installed: installed(),
        installation_exists: path.is_file(),
        path,
        associations: associations(data)?,
    })
}

pub fn open_windows_defaults() -> Result<(), String> {
    if !installed() {
        return Err("请先安装 HayakuReader。".to_owned());
    }
    shell_open("ms-settings:defaultapps?registeredAppUser=HayakuReader")
}

pub fn apply_installation(
    data: &Path,
    extensions: &[String],
    install: bool,
) -> Result<Option<Restart>, String> {
    if extensions
        .iter()
        .any(|ext| !EXTENSIONS.contains(&ext.as_str()))
    {
        return Err("包含无效的文件扩展名".to_owned());
    }
    if install && !installed() {
        let target = installed_path().map_err(|e| e.to_string())?;
        if target.exists() {
            return Err("HayakuReader 已安装。".to_owned());
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        copy_binary(&exe, &target).map_err(|e| e.to_string())?;
        write_json(&data.join("installed-version.json"), &VERSION).map_err(|e| e.to_string())?;
        register(data, extensions).map_err(|e| e.to_string())?;
        create_shortcuts(&target).map_err(|e| e.to_string())?;
        return Ok(Some(Restart::Installed));
    }
    if !installed() {
        return Err("请先安装 HayakuReader 再修改文件关联。".to_owned());
    }
    register(data, extensions).map_err(|e| e.to_string())?;
    Ok(None)
}

fn http(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .user_agent("HayakuReader")
        .build()
        .into()
}

pub fn check_latest_release() -> Result<Option<Release>, String> {
    let check = || -> Result<Option<Release>, String> {
        let mut response = match http(Duration::from_secs(8)).get(RELEASE_API).call() {
            Ok(response) => response,
            Err(ureq::Error::StatusCode(404)) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };
        let release: Release = response
            .body_mut()
            .read_json()
            .map_err(|error| error.to_string())?;
        Ok(is_newer_version(&release.tag_name, VERSION).then_some(release))
    };
    check().or_else(|_| check())
}

pub fn download_and_stage_update(
    data: &Path,
    release: &Release,
    progress_slot: &Arc<Mutex<Option<DownloadProgress>>>,
) -> Result<Restart, String> {
    if !installed() {
        return Err("请先安装 HayakuReader 再应用更新。".to_owned());
    }
    let asset = release
        .assets
        .iter()
        .find(|asset| asset.name == "HayakuReader.exe")
        .ok_or_else(|| "该发布版本没有 Windows 可执行文件".to_owned())?;
    let expected = format!(
        "{REPO}/releases/download/{}/HayakuReader.exe",
        release.tag_name
    );
    if asset.browser_download_url != expected {
        return Err("发布文件下载地址异常".to_owned());
    }
    let hash = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .ok_or_else(|| "该发布版本缺少 SHA-256 校验值".to_owned())?;

    {
        let mut slot = progress_slot.lock().map_err(|_| "锁状态异常".to_owned())?;
        if slot.is_some() {
            return Err("更新正在下载中".to_owned());
        }
        *slot = Some(DownloadProgress {
            downloaded: 0,
            total: asset.size,
            bytes_per_second: 0,
        });
    }

    let result = (|| {
        let mut response = http(Duration::from_secs(180))
            .get(expected)
            .call()
            .map_err(|e| e.to_string())?;
        let mut reader = response
            .body_mut()
            .with_config()
            .limit(128 * 1024 * 1024)
            .reader();
        let mut file = tempfile::NamedTempFile::new_in(data).map_err(|e| e.to_string())?;
        let mut checksum = Sha256::new();
        let mut buffer = [0_u8; 64 * 1024];
        let mut downloaded = 0u64;
        let mut sampled_bytes = 0u64;
        let mut sampled_at = std::time::Instant::now();
        let mut signature = Vec::<u8>::with_capacity(2);
        loop {
            let count = reader.read(&mut buffer).map_err(|e| e.to_string())?;
            if count == 0 {
                break;
            }
            if signature.len() < 2 {
                signature.extend_from_slice(&buffer[..count.min(2 - signature.len())]);
            }
            checksum.update(&buffer[..count]);
            file.write_all(&buffer[..count]).map_err(|e| e.to_string())?;
            downloaded += count as u64;
            let elapsed = sampled_at.elapsed();
            if let Ok(mut slot) = progress_slot.lock()
                && let Some(progress) = slot.as_mut()
            {
                progress.downloaded = downloaded;
                if elapsed >= Duration::from_millis(400) {
                    progress.bytes_per_second =
                        ((downloaded - sampled_bytes) as f64 / elapsed.as_secs_f64()) as u64;
                    sampled_bytes = downloaded;
                    sampled_at = std::time::Instant::now();
                }
            }
        }
        if signature != b"MZ"
            || downloaded != asset.size
            || format!("{:x}", checksum.finalize()) != hash
        {
            return Err("更新文件校验失败".to_owned());
        }
        let exe = data.join(format!("update-{}.exe", Uuid::new_v4()));
        file.as_file().sync_all().map_err(|e| e.to_string())?;
        file.persist(&exe).map_err(|e| e.to_string())?;
        Ok(Restart::Update { executable: exe })
    })();
    if let Ok(mut slot) = progress_slot.lock() {
        *slot = None;
    }
    result
}

pub fn allow_set_foreground_window() {
    const ASFW_ANY: u32 = u32::MAX;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn AllowSetForegroundWindow(process_id: u32) -> i32;
    }
    unsafe {
        AllowSetForegroundWindow(ASFW_ANY);
    }
}

// WINDOWPLACEMENT stores the normal rectangle even while maximized, in Windows
// workspace coordinates, so moving between DPI settings does not involve UI zoom.
mod window_state {
    use super::*;
    type Hwnd = *mut core::ffi::c_void;
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
    struct Point { x: i32, y: i32 }
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
    struct Rect { left: i32, top: i32, right: i32, bottom: i32 }
    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
    struct Placement {
        length: u32, flags: u32, show_cmd: u32,
        min_position: Point, max_position: Point, normal_position: Rect,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(callback: unsafe extern "system" fn(Hwnd, isize) -> i32, data: isize) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: Hwnd) -> i32;
        fn GetWindowTextW(hwnd: Hwnd, text: *mut u16, count: i32) -> i32;
        fn GetWindowPlacement(hwnd: Hwnd, placement: *mut Placement) -> i32;
        fn SetWindowPlacement(hwnd: Hwnd, placement: *const Placement) -> i32;
    }
    unsafe extern "system" fn find_window(hwnd: Hwnd, data: isize) -> i32 {
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == std::process::id() && IsWindowVisible(hwnd) != 0 {
                // winit also owns a visible event-target helper window. Only the
                // actual reader window has this title (including during splash).
                let mut title = [0u16; 256];
                let count = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
                if count > 0 && String::from_utf16_lossy(&title[..count as usize]).starts_with("HayakuReader") {
                    *(data as *mut Hwnd) = hwnd;
                    return 0;
                }
            }
        }
        1
    }
    fn current_window() -> Hwnd {
        let mut hwnd: Hwnd = std::ptr::null_mut();
        unsafe { EnumWindows(find_window, (&mut hwnd as *mut Hwnd) as isize); }
        hwnd
    }
    fn normalize(placement: &mut Placement) {
        // Restore a minimized window to its preceding normal/maximized state.
        placement.show_cmd = if placement.show_cmd == 3 || (matches!(placement.show_cmd, 2 | 6 | 7 | 11) && placement.flags & 2 != 0) { 3 } else { 1 };
        placement.flags = 0;
        placement.length = std::mem::size_of::<Placement>() as u32;
    }
    pub(super) fn save(data: &Path) {
        let hwnd = current_window();
        let mut placement = Placement { length: std::mem::size_of::<Placement>() as u32, ..Default::default() };
        if !hwnd.is_null() && unsafe { GetWindowPlacement(hwnd, &mut placement) } != 0 {
            normalize(&mut placement);
            let _ = write_json(&data.join("window-state.json"), &placement);
        }
    }
    pub(super) fn restore(data: &Path) -> bool {
        let Ok(mut placement) = read_json::<Placement>(&data.join("window-state.json")) else { return true; };
        let rect = placement.normal_position;
        if i64::from(rect.right) - i64::from(rect.left) < 300
            || i64::from(rect.bottom) - i64::from(rect.top) < 200 { return true; }
        normalize(&mut placement);
        let hwnd = current_window();
        if hwnd.is_null() { return false; }
        unsafe { SetWindowPlacement(hwnd, &placement); }
        true
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn minimized_state_retains_maximized_restore_and_normal_bounds() {
            let mut placement = Placement { show_cmd: 2, flags: 2,
                normal_position: Rect { left: 100, top: 120, right: 1100, bottom: 820 },
                ..Default::default() };
            normalize(&mut placement);
            assert_eq!(placement.show_cmd, 3);
            assert_eq!(placement.normal_position.left, 100);
            let encoded = serde_json::to_string(&placement).unwrap();
            let decoded: Placement = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded.normal_position.bottom, 820);
            placement.flags = 0;
            placement.show_cmd = 2;
            normalize(&mut placement);
            assert_eq!(placement.show_cmd, 1);
        }
    }
}

pub fn save_window_state(data: &Path) { window_state::save(data); }
pub fn restore_window_state(data: &Path) -> bool { window_state::restore(data) }

pub fn bring_current_process_window_to_front() {
    type Hwnd = *mut core::ffi::c_void;
    const SW_RESTORE: i32 = 9;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumWindows(
            proc: unsafe extern "system" fn(Hwnd, isize) -> i32,
            lparam: isize,
        ) -> i32;
        fn GetWindowThreadProcessId(hwnd: Hwnd, process_id: *mut u32) -> u32;
        fn IsWindowVisible(hwnd: Hwnd) -> i32;
        fn IsIconic(hwnd: Hwnd) -> i32;
        fn ShowWindow(hwnd: Hwnd, cmd_show: i32) -> i32;
        fn BringWindowToTop(hwnd: Hwnd) -> i32;
        fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcessId() -> u32;
    }

    struct SearchState {
        pid: u32,
        found: Hwnd,
    }

    unsafe extern "system" fn enum_proc(hwnd: Hwnd, lparam: isize) -> i32 {
        unsafe {
            let state = &mut *(lparam as *mut SearchState);
            let mut win_pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut win_pid);
            if win_pid == state.pid && IsWindowVisible(hwnd) != 0 {
                state.found = hwnd;
                return 0;
            }
            1
        }
    }

    let mut state = SearchState {
        pid: unsafe { GetCurrentProcessId() },
        found: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(enum_proc, (&mut state as *mut SearchState) as isize);
        if !state.found.is_null() {
            if IsIconic(state.found) != 0 {
                ShowWindow(state.found, SW_RESTORE);
            }
            BringWindowToTop(state.found);
            SetForegroundWindow(state.found);
        }
    }
}

pub fn restart(request: Restart) -> io::Result<()> {
    match request {
        Restart::Installed => {
            installed_command(&installed_path()?, [], true)?.spawn()?;
        }
        Restart::Update { executable } => {
            Command::new(executable)
                .args(["--apply-update", VERSION])
                .spawn()?;
        }
    }
    Ok(())
}

pub fn apply_update(
    data: &Path,
    version: &str,
    paths: impl IntoIterator<Item = std::ffi::OsString>,
) -> io::Result<()> {
    let source = std::env::current_exe()?;
    if source
        .parent()
        .and_then(|parent| parent.canonicalize().ok())
        != Some(data.canonicalize()?)
        || !source
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("update-"))
        || parse_version(version) != parse_version(VERSION)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid HayakuReader update",
        ));
    }
    let target = installed_path()?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.join("instance.lock"))?;
    'replace: loop {
        for _ in 0..20 {
            match lock.try_lock() {
                Ok(()) => match copy_binary(&source, &target) {
                    Ok(()) => break 'replace,
                    Err(error) if matches!(error.raw_os_error(), Some(5 | 32 | 33)) => {
                        lock.unlock()?
                    }
                    Err(error) => return Err(error),
                },
                Err(std::fs::TryLockError::WouldBlock) => {}
                Err(error) => return Err(error.into()),
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let answer = rfd::MessageDialog::new()
            .set_title("HayakuReader")
            .set_level(rfd::MessageLevel::Warning)
            .set_description("更新尚未能替换旧版本。请关闭旧版 HayakuReader。如果它仍在运行，可在任务管理器中结束旧进程，再点「确定」重试。\n\nClose the previous HayakuReader instance, or end it in Task Manager if it is stuck, then choose OK to retry.")
            .set_buttons(rfd::MessageButtons::OkCancel)
            .show();
        if answer != rfd::MessageDialogResult::Ok {
            return Ok(());
        }
    }
    let mut launch = finish_update(data, &source, &target, paths)?;
    drop(lock);
    launch.spawn()?;
    Ok(())
}

fn finish_update(
    data: &Path,
    source: &Path,
    target: &Path,
    paths: impl IntoIterator<Item = std::ffi::OsString>,
) -> io::Result<Command> {
    if crate::storage::file_digest(source)? != crate::storage::file_digest(target)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "更新后的 EXE 文件校验失败",
        ));
    }
    write_json(&data.join("installed-version.json"), &VERSION)?;
    // The old process may have exited before consuming the restart request.
    // Clear it while holding the instance lock so the new process stays open.
    match fs::remove_file(data.join("request-restart")) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    installed_command(target, paths, true)
}

pub fn report_replace_failure(error: &dyn std::error::Error) {
    let answer = rfd::MessageDialog::new()
        .set_title("HayakuReader")
        .set_level(rfd::MessageLevel::Error)
        .set_description(format!(
            "更新失败 / Update failed\n{error}\n\n打开 GitHub Release 手动下载？ / Open GitHub Releases to download manually?\n{REPO}/releases/latest"
        ))
        .set_buttons(rfd::MessageButtons::YesNo)
        .show();
    if answer == rfd::MessageDialogResult::Yes {
        let _ = shell_open(&format!("{REPO}/releases/latest"));
    }
}

pub fn windows_text_scale_factor() -> f32 {
    let value: Option<u32> = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Accessibility")
        .and_then(|key| key.get_value("TextScaleFactor"))
        .ok();
    match value {
        Some(v) if (100..=225).contains(&v) => (v as f32 / 100.0).clamp(1.0, 2.25),
        _ => 1.0,
    }
}

pub fn windows_system_dpi_scale() -> f32 {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDpiForSystem() -> u32;
    }
    let dpi = unsafe { GetDpiForSystem() };
    if dpi >= 96 {
        (dpi as f32 / 96.0).clamp(1.0, 4.0)
    } else {
        1.0
    }
}

pub fn windows_system_prefers_dark() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|key| key.get_value::<u32, _>("AppsUseLightTheme"))
        .is_ok_and(|val| val == 0)
}

pub fn format_local_timestamp(epoch_secs: u64) -> String {
    if epoch_secs == 0 {
        return String::new();
    }
    #[repr(C)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct SystemTime {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn FileTimeToLocalFileTime(
            lp_file_time: *const FileTime,
            lp_local_file_time: *mut FileTime,
        ) -> i32;
        fn FileTimeToSystemTime(
            lp_file_time: *const FileTime,
            lp_system_time: *mut SystemTime,
        ) -> i32;
    }
    let Some(ticks) = epoch_secs
        .checked_add(11_644_473_600)
        .and_then(|secs| secs.checked_mul(10_000_000))
    else {
        return String::new();
    };
    let utc = FileTime {
        dw_low_date_time: ticks as u32,
        dw_high_date_time: (ticks >> 32) as u32,
    };
    let mut local = FileTime {
        dw_low_date_time: 0,
        dw_high_date_time: 0,
    };
    let mut sys = SystemTime::default();
    unsafe {
        if FileTimeToLocalFileTime(&utc, &mut local) == 0 {
            return String::new();
        }
        if FileTimeToSystemTime(&local, &mut sys) == 0 {
            return String::new();
        }
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        sys.w_year, sys.w_month, sys.w_day, sys.w_hour, sys.w_minute
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registers_selected_formats_and_restores_previous_default() -> io::Result<()> {
        let path = format!(r"Software\HayakuReader-test-{}", Uuid::new_v4());
        let profile = RegKey::predef(HKEY_CURRENT_USER);
        let data = tempfile::tempdir()?;
        let exe = data.path().join("HayakuReader.exe");
        let result = (|| {
            let (test_root, _) = profile.create_subkey(&path)?;
            test_root
                .create_subkey(r"Software\Classes\.pdf")?
                .0
                .set_value("", &"OtherPDF")?;
            let defaults = association_defaults();
            register_associations(&test_root, data.path(), &exe, &defaults)?;
            let selected = test_root.open_subkey(format!(r"{CAPABILITIES}\FileAssociations"))?;
            assert_eq!(selected.get_value::<String, _>(".pdf")?, "HayakuReader.pdf");
            for ext in [".html", ".htm", ".xhtml", ".xml", ".doc", ".docx", ".txt"] {
                assert!(selected.get_value::<String, _>(ext).is_err());
            }
            let pdf_command = test_root
                .open_subkey(r"Software\Classes\HayakuReader.pdf\shell\open\command")?;
            assert_eq!(
                pdf_command.get_value::<String, _>("")?,
                format!("\"{}\" \"%1\"", exe.display())
            );
            let pdf_icon =
                test_root.open_subkey(r"Software\Classes\HayakuReader.pdf\DefaultIcon")?;
            assert_eq!(
                pdf_icon.get_value::<String, _>("")?,
                format!("\"{}\",-101", exe.display())
            );
            let txt_icon =
                test_root.open_subkey(r"Software\Classes\HayakuReader.txt\DefaultIcon")?;
            assert_eq!(
                txt_icon.get_value::<String, _>("")?,
                format!("\"{}\",-103", exe.display())
            );
            register_associations(&test_root, data.path(), &exe, &["txt".to_owned()])?;
            assert_eq!(
                test_root
                    .open_subkey(r"Software\Classes\.pdf")?
                    .get_value::<String, _>("")?,
                "OtherPDF"
            );
            assert_eq!(selected.get_value::<String, _>(".txt")?, "HayakuReader.txt");
            Ok::<(), io::Error>(())
        })();
        let cleanup = profile.delete_subkey_all(&path);
        result.and(cleanup)
    }

    #[test]
    fn every_supported_extension_has_unique_icon_resource_id() {
        let mut seen = std::collections::BTreeSet::new();
        for ext in EXTENSIONS {
            let id = icon_resource_id(ext);
            assert!(id >= 101, "missing dedicated icon id for {ext}");
            assert!(seen.insert(id), "duplicate icon id {id} for {ext}");
        }
        assert_eq!(seen.len(), EXTENSIONS.len());
    }

    #[test]
    fn parses_and_orders_semver_versions() {
        assert!(is_newer_version("0.3.0-alpha.2", "0.3.0-alpha.1"));
        assert!(is_newer_version("0.3.0-alpha.10", "0.3.0-alpha.2"));
        assert!(is_newer_version("0.3.0-beta.1", "0.3.0-alpha.9"));
        assert!(is_newer_version("v0.3.0-alpha.3", "0.3.0-alpha.2"));
        assert!(is_newer_version("0.3.0", "0.3.0-rc.1"));
        assert!(is_newer_version("0.3.0-rc.1", "0.3.0-beta.1"));
        assert!(is_newer_version("0.3.0-beta.1", "0.3.0-alpha.2"));
        assert!(is_newer_version("0.3.0-alpha.1", "0.2.7"));
        assert!(!is_newer_version("0.3.0-alpha.2", "0.3.0-alpha.2"));
        assert!(!is_newer_version("0.3.0-alpha.1", "0.3.0-alpha.2"));
        assert!(parse_version("0.2").is_none());
        assert!(parse_version("0.3.0-").is_none());
    }

    #[test]
    fn cleanup_updates_removes_only_update_executables() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let stale = dir.path().join("update-1234.exe");
        let keep_json = dir.path().join("recent.json");
        let keep_other = dir.path().join("update-notes.txt");
        fs::write(&stale, b"MZ")?;
        fs::write(&keep_json, b"[]")?;
        fs::write(&keep_other, b"notes")?;
        cleanup_updates(dir.path());
        assert!(!stale.exists());
        assert!(keep_json.exists());
        assert!(keep_other.exists());
        Ok(())
    }

    #[test]
    fn creates_windows_shortcut_files() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let exe = dir.path().join("HayakuReader.exe");
        fs::write(&exe, b"MZ")?;
        let desktop_lnk = dir.path().join("Desktop").join("HayakuReader.lnk");
        let start_lnk = dir.path().join("Programs").join("HayakuReader.lnk");
        run_shortcut_script(&exe, Some(&[&desktop_lnk, &start_lnk]))?;
        assert!(fs::metadata(&desktop_lnk)?.len() > 0);
        assert!(fs::metadata(&start_lnk)?.len() > 0);
        Ok(())
    }

    #[test]
    fn validates_external_link_schemes() {
        assert!(validate_external_url("https://example.com/path?a=1").is_ok());
        assert!(validate_external_url(" http://example.com ").is_ok());
        assert!(validate_external_url("mailto:reader@example.com").is_ok());
        assert!(validate_external_url("javascript:alert(1)").is_err());
        assert!(validate_external_url("file:///C:/Windows/win.ini").is_err());
        assert!(validate_external_url(r"C:\Windows\notepad.exe").is_err());
        assert!(validate_external_url("http://").is_err());
    }

    #[test]
    fn installed_path_does_not_contain_forward_slash() -> io::Result<()> {
        let path = installed_path()?;
        assert!(!path.to_string_lossy().contains('/'));
        Ok(())
    }

    #[test]
    fn formats_local_timestamps() {
        assert_eq!(format_local_timestamp(0), "");
        let formatted = format_local_timestamp(1_700_000_000);
        assert_eq!(formatted.len(), 16);
        let bytes = formatted.as_bytes();
        assert_eq!(bytes[4], b'-');
        assert_eq!(bytes[7], b'-');
        assert_eq!(bytes[10], b' ');
        assert_eq!(bytes[13], b':');
        for (idx, byte) in bytes.iter().enumerate() {
            if !matches!(idx, 4 | 7 | 10 | 13) {
                assert!(
                    byte.is_ascii_digit(),
                    "expected digit at {idx} in {formatted}"
                );
            }
        }
    }

    #[test]
    fn same_version_rebuilds_prompt_without_downgrading_stable_installations() {
        assert!(should_trigger_manual_update("0.3.2", "0.3.2", true));
        assert!(should_trigger_manual_update("v0.3.2", "0.3.2", true));
        assert!(should_trigger_manual_update("0.3.2+new", "0.3.2+old", true));
        assert!(!should_trigger_manual_update("0.3.2", "0.3.2", false));
        assert!(!should_trigger_manual_update("0.3.1", "0.3.2", true));
        assert!(should_trigger_manual_update("0.3.3", "0.3.2", false));
        assert!(should_trigger_manual_update("0.3.2", "", true));
        assert!(!should_trigger_manual_update("0.3.2", "", false));
    }

    #[test]
    fn replaced_binary_is_verified_and_relaunched_from_install_directory() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let data = dir.path().join("data");
        fs::create_dir(&data)?;
        let source = data.join("update-test.exe");
        let target = dir.path().join("Programs/HayakuReader/HayakuReader.exe");
        fs::write(&source, b"new binary with the same version")?;
        copy_binary(&source, &target)?;
        fs::write(&target, b"old binary with the same version")?;
        fs::write(data.join("request-restart"), [])?;
        assert!(finish_update(&data, &source, &target, []).is_err());
        assert!(data.join("request-restart").exists());
        assert!(!data.join("installed-version.json").exists());

        copy_binary(&source, &target)?;
        let document = dir.path().join("document with spaces.pdf").into_os_string();
        let command = finish_update(&data, &source, &target, [document.clone()])?;
        assert_eq!(command.get_program(), target.as_os_str());
        assert_eq!(command.get_current_dir(), target.parent());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec![std::ffi::OsStr::new("--relaunch"), document.as_os_str()]
        );
        assert!(!data.join("request-restart").exists());
        assert_eq!(
            read_json::<String>(&data.join("installed-version.json"))?,
            VERSION
        );
        // No stale restart request must also be a successful update.
        drop(finish_update(&data, &source, &target, [])?);
        Ok(())
    }

    #[test]
    fn alpha_versions_force_manual_update_even_without_version_bump() {
        assert!(is_alpha_version("0.3.0-alpha.7"));
        assert!(is_alpha_version("0.3.0-alpha"));
        assert!(is_alpha_version("0.3.0-alpha1"));
        assert!(is_alpha_version("v0.3.0-ALPHA.2"));

        assert!(!is_alpha_version("0.3.0"));
        assert!(!is_alpha_version("0.3.0-beta.1"));
        assert!(!is_alpha_version("0.3.0-rc.1"));

        assert!(should_trigger_manual_update("0.3.0-alpha.7", "0.3.0-alpha.7", false));
        assert!(should_trigger_manual_update("0.3.0-alpha.6", "0.3.0-alpha.7", false));
        assert!(should_trigger_manual_update("0.3.0-alpha.7", "", false));

        assert!(!should_trigger_manual_update("0.3.0-beta.1", "0.3.0-beta.1", false));
        assert!(!should_trigger_manual_update("0.3.0", "0.3.0", false));
        assert!(should_trigger_manual_update("0.3.1", "0.3.0", false));
    }
}
