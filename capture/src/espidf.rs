//! ESP-IDF 工程：定位 IDF 环境、用 `idf.py` 编译、用 `esptool` 经串口烧录。
//!
//! 不依赖“ESP-IDF 命令行”窗口：直接用 IDF 自带的 `idf_tools.py export` 取得环境变量，
//! 与官方 export 脚本的做法一致。烧录地址全部取自编译生成的 `flasher_args.json`。

use crate::build::{parse_gcc_clang_diagnostics, tail_lines, BuildRequest, GenericTargetInfo, UnifiedProjectInfo};
use crate::elf::{inspect_elf, MemoryFootprint};
use crate::keil::{run_command_captured, run_command_polled, BuildResult};
use crate::progress;
use regex::Regex;
use serde::Serialize;
use serde_json::Value;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Instant;

/// 首次编译要构建整个 IDF，LVGL 工程在 Windows 上可能超过十分钟。
pub const BUILD_TIMEOUT_SECS: u64 = 1800;
const FLASH_TIMEOUT_SECS: u64 = 600;

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn is_root_cmake(path: &Path) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?m)^[^#\n]*tools/cmake/project\.cmake").unwrap());
    fs::read_to_string(path).is_ok_and(|t| re.is_match(&t))
}

/// 该 CMakeLists.txt 所属的 ESP-IDF 工程根文件。选中组件（如 main/）的文件时归到它的工程。
pub fn project_root_file(cmake_lists: &Path) -> Option<PathBuf> {
    if is_root_cmake(cmake_lists) {
        return Some(cmake_lists.to_path_buf());
    }
    let text = fs::read_to_string(cmake_lists).ok()?;
    if !text.contains("idf_component_register") {
        return None;
    }
    cmake_lists
        .ancestors()
        .skip(2)
        .take(3)
        .map(|d| d.join("CMakeLists.txt"))
        .find(|p| is_root_cmake(p))
}

pub fn is_project(path: &str) -> bool {
    let p = Path::new(path.trim());
    let file = if p.is_dir() { p.join("CMakeLists.txt") } else { p.to_path_buf() };
    file.file_name().is_some_and(|n| n.eq_ignore_ascii_case("CMakeLists.txt"))
        && project_root_file(&file).is_some()
}

fn target_in(path: &Path) -> Option<String> {
    fs::read_to_string(path).ok()?.lines().find_map(|l| {
        let v = l.trim().strip_prefix("CONFIG_IDF_TARGET=")?;
        Some(v.trim().trim_matches('"').to_owned()).filter(|s| !s.is_empty())
    })
}

/// 工程选定的芯片，如 `esp32s3`。还没有选过时为 `None`。
fn project_target(dir: &Path) -> Option<String> {
    target_in(&dir.join("sdkconfig"))
        .or_else(|| {
            read_json(&dir.join("build/project_description.json"))?["target"]
                .as_str()
                .map(str::to_owned)
        })
        .or_else(|| target_in(&dir.join("sdkconfig.defaults")))
}

/// 工程选定的芯片。`path` 是工程目录或其中的 CMakeLists.txt。
pub fn project_chip(path: &str) -> Option<String> {
    let p = Path::new(path.trim());
    let dir = if p.is_dir() { p } else { p.parent()? };
    project_target(dir).as_deref().and_then(idf_target_name)
}

/// `ESP32-S3`、`esp32s3` 等写法统一为 IDF 的目标名。
pub fn idf_target_name(device: &str) -> Option<String> {
    let t: String = device
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"^esp32(s\d+|c\d+|h\d+|p\d+)?").unwrap());
    re.find(&t).map(|m| m.as_str().to_owned())
}

struct BuildOutput {
    elf: Option<PathBuf>,
    bin: Option<PathBuf>,
    map: Option<PathBuf>,
}

fn build_output(dir: &Path) -> BuildOutput {
    let build = dir.join("build");
    let desc = read_json(&build.join("project_description.json"));
    let file = |key: &str| {
        let name = desc.as_ref()?[key].as_str()?;
        Some(build.join(name)).filter(|p| p.is_file())
    };
    let elf = file("app_elf");
    BuildOutput {
        map: elf.as_ref().map(|e| e.with_extension("map")).filter(|p| p.is_file()),
        bin: file("app_bin"),
        elf,
    }
}

pub fn inspect(root_file: &Path) -> UnifiedProjectInfo {
    let dir = root_file.parent().unwrap_or(Path::new("."));
    let target = project_target(dir);
    let out = build_output(dir);
    let text = |p: &Option<PathBuf>| p.as_ref().map(|p| p.display().to_string());
    let mut notes = vec!["ESP-IDF 工程：使用 idf.py 编译，经串口（esptool）烧录".to_owned()];
    if target.is_none() {
        notes.push("工程还没有选定芯片，首次编译会采用“目标芯片型号”里填写的型号".to_owned());
    }
    UnifiedProjectInfo {
        kind: "esp_idf".into(),
        project_path: root_file.display().to_string(),
        project_dir: dir.display().to_string(),
        targets: vec![GenericTargetInfo {
            name: target.clone().unwrap_or_else(|| "default".into()),
            device: target,
            firmware_path: text(&out.bin),
            elf_path: text(&out.elf),
            hex_path: None,
            map_path: text(&out.map),
            rtt_address: None,
            flash_limit_bytes: None,
            ram_limit_bytes: None,
        }],
        presets: Vec::new(),
        notes,
    }
}

// ---------------------------------------------------------------- IDF 环境

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdfEnv {
    pub idf_path: PathBuf,
    pub python: PathBuf,
    pub tools_path: Option<PathBuf>,
    git_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Registered {
    idf_path: PathBuf,
    python: Option<PathBuf>,
    tools_path: Option<PathBuf>,
    git_dir: Option<PathBuf>,
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn tools_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = env_path("IDF_TOOLS_PATH").into_iter().collect();
    for home in [env_path("USERPROFILE"), env_path("HOME")].into_iter().flatten() {
        dirs.push(home.join(".espressif"));
    }
    if cfg!(windows) {
        dirs.push("C:/Espressif".into());
        dirs.push("C:/Espressif/tools".into());
    }
    dirs
}

/// 读取安装器留下的登记文件：离线安装器 / VS Code 的 `esp_idf.json`，
/// 新版安装管理器的 `eim_idf.json`，以及 install 脚本的 `idf-env.json`。
fn registered_in(dir: &Path) -> Vec<Registered> {
    let path_of = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(PathBuf::from);
    let mut out = Vec::new();
    for name in ["esp_idf.json", "eim_idf.json", "tools/eim_idf.json", "idf-env.json"] {
        let Some(doc) = read_json(&dir.join(name)) else { continue };
        let selected = doc["idfSelectedId"].as_str().unwrap_or_default();
        let entries: Vec<(String, &Value)> = match &doc["idfInstalled"] {
            Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v)).collect(),
            Value::Array(a) => a
                .iter()
                .map(|v| (v["id"].as_str().unwrap_or_default().to_owned(), v))
                .collect(),
            _ => continue,
        };
        let (mut first, mut rest) = (Vec::new(), Vec::new());
        for (id, v) in entries {
            let Some(idf_path) = path_of(&v["path"]) else { continue };
            let item = Registered {
                idf_path,
                python: path_of(&v["python"]),
                tools_path: path_of(&v["idfToolsPath"])
                    .or_else(|| path_of(&doc["idfToolsPath"]))
                    .or_else(|| Some(dir.to_path_buf())),
                git_dir: path_of(&doc["gitPath"]).and_then(|g| g.parent().map(Path::to_path_buf)),
            };
            if !selected.is_empty() && id == selected { &mut first } else { &mut rest }.push(item);
        }
        out.append(&mut first);
        out.append(&mut rest);
    }
    out
}

fn idf_version(idf: &Path) -> Option<String> {
    let text = fs::read_to_string(idf.join("tools/cmake/version.cmake")).ok()?;
    let part = |key: &str| {
        text.lines().find_map(|l| {
            let v = l.trim().strip_prefix("set(")?.trim().strip_prefix(key)?;
            v.starts_with(char::is_whitespace)
                .then(|| v.trim().trim_end_matches(')').trim().to_owned())
        })
    };
    Some(format!("{}.{}", part("IDF_VERSION_MAJOR")?, part("IDF_VERSION_MINOR")?))
}

fn venv_python(venv: &Path) -> Option<PathBuf> {
    ["Scripts/python.exe", "bin/python", "bin/python3"]
        .iter()
        .map(|p| venv.join(p))
        .find(|p| p.is_file())
}

/// IDF 的每个大小版本有独立的 Python 环境，混用会缺包，因此必须按版本匹配。
fn python_for(idf: &Path, tools: &[PathBuf]) -> Option<(PathBuf, PathBuf)> {
    let prefix = format!("idf{}_py", idf_version(idf)?);
    tools.iter().find_map(|t| {
        let mut envs: Vec<PathBuf> = fs::read_dir(t.join("python_env"))
            .ok()?
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
            .map(|e| e.path())
            .collect();
        envs.sort();
        envs.iter().rev().find_map(|v| venv_python(v)).map(|p| (p, t.clone()))
    })
}

fn is_idf(dir: &Path) -> bool {
    dir.join("tools/idf.py").is_file() && dir.join("tools/idf_tools.py").is_file()
}

fn same_dir(a: &Path, b: &Path) -> bool {
    let key = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    key(a) == key(b)
}

/// 依次尝试：手动指定 → 该工程上次编译所用 → IDF_PATH → 安装器登记。
pub fn discover(project_dir: &Path, custom: Option<&str>) -> Result<IdfEnv, String> {
    discover_with(project_dir, custom, env_path("IDF_PATH"), &tools_dirs())
}

fn discover_with(
    project_dir: &Path,
    custom: Option<&str>,
    env_idf: Option<PathBuf>,
    tools: &[PathBuf],
) -> Result<IdfEnv, String> {
    let registered: Vec<Registered> = tools.iter().flat_map(|d| registered_in(d)).collect();
    let custom = custom.map(str::trim).filter(|s| !s.is_empty()).map(PathBuf::from);
    if let Some(c) = custom.as_ref().filter(|c| !is_idf(c)) {
        return Err(format!("指定的 ESP-IDF 目录无效（缺少 tools/idf.py）：{}", c.display()));
    }
    let previous = read_json(&project_dir.join("build/project_description.json"))
        .and_then(|d| d["idf_path"].as_str().map(PathBuf::from));
    let candidates: Vec<PathBuf> = match custom {
        Some(c) => vec![c],
        None => previous
            .into_iter()
            .chain(env_idf)
            .chain(registered.iter().map(|r| r.idf_path.clone()))
            .filter(|p| is_idf(p))
            .collect(),
    };
    for idf in &candidates {
        let known = registered.iter().find(|r| same_dir(&r.idf_path, idf));
        if let Some((python, r)) = known.and_then(|r| {
            r.python.clone().filter(|p| p.is_file()).map(|p| (p, r))
        }) {
            return Ok(IdfEnv {
                idf_path: idf.clone(),
                python,
                tools_path: r.tools_path.clone(),
                git_dir: r.git_dir.clone(),
            });
        }
        let mut dirs: Vec<PathBuf> = known.and_then(|r| r.tools_path.clone()).into_iter().collect();
        dirs.extend_from_slice(tools);
        if let Some((python, t)) = python_for(idf, &dirs) {
            return Ok(IdfEnv {
                idf_path: idf.clone(),
                python,
                tools_path: Some(t),
                git_dir: known.and_then(|r| r.git_dir.clone()),
            });
        }
    }
    Err(match candidates.first() {
        Some(idf) => format!(
            "找到了 ESP-IDF（{}），但没有找到它的 Python 环境，请先运行该目录下的 install 脚本",
            idf.display()
        ),
        None => "没有找到 ESP-IDF。请先安装 ESP-IDF，或在设置中填写 ESP-IDF 目录（包含 tools/idf.py 的那一层）".into(),
    })
}

fn python_command(env: &IdfEnv) -> Command {
    let mut cmd = Command::new(&env.python);
    cmd.env("IDF_PATH", &env.idf_path)
        .env("PYTHONIOENCODING", "utf-8")
        .env("PYTHONUNBUFFERED", "1");
    if let Some(t) = &env.tools_path {
        cmd.env("IDF_TOOLS_PATH", t);
    }
    if let Some(v) = idf_version(&env.idf_path) {
        cmd.env("ESP_IDF_VERSION", v);
    }
    if let Some(venv) = env.python.parent().and_then(Path::parent) {
        cmd.env("IDF_PYTHON_ENV_PATH", venv);
    }
    // MSYS 与外部 Python 变量会让 idf.py 拒绝运行或载入错误的包。
    for key in ["MSYSTEM", "PYTHONHOME", "PYTHONPATH"] {
        cmd.env_remove(key);
    }
    cmd
}

fn parse_export(text: &str, current_path: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| l.trim().split_once('='))
        .filter(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .map(|(k, v)| {
            let v = v.replace("%PATH%", current_path).replace("$PATH", current_path);
            (k.to_owned(), v)
        })
        .collect()
}

fn exported_env(env: &IdfEnv) -> Result<Vec<(String, OsString)>, String> {
    let mut cmd = python_command(env);
    cmd.arg(env.idf_path.join("tools/idf_tools.py"))
        .args(["export", "--format", "key-value"]);
    let (code, _, out) = run_command_captured(&mut cmd, 60, "idf_tools.py")?;
    if code != Some(0) {
        return Err(format!(
            "ESP-IDF 环境不完整，请重新运行 {} 下的 install 脚本。\n{}",
            env.idf_path.display(),
            tail_lines(&out, 12)
        ));
    }
    let mut path = std::env::var("PATH").unwrap_or_default();
    if let Some(git) = &env.git_dir {
        path = format!("{path}{}{}", if cfg!(windows) { ';' } else { ':' }, git.display());
    }
    let mut vars = parse_export(&out, &path);
    if !vars.iter().any(|(k, _)| k.eq_ignore_ascii_case("PATH")) {
        vars.push(("PATH".into(), path));
    }
    Ok(vars.into_iter().map(|(k, v)| (k, v.into())).collect())
}

// ---------------------------------------------------------------- 编译

pub fn build(root_file: &Path, req: &BuildRequest<'_>) -> Result<BuildResult, String> {
    let started = Instant::now();
    let dir = root_file.parent().unwrap_or(Path::new("."));
    let wanted = req
        .target_name
        .and_then(idf_target_name)
        .or_else(|| req.device_hint.and_then(idf_target_name));
    let current = project_target(dir);
    if let (Some(w), Some(c)) = (req.target_name.and_then(idf_target_name), &current) {
        if w != *c {
            return Err(format!(
                "工程当前选定的芯片是 {c}，不是 {w}。更换芯片会重置 sdkconfig，请自行运行 idf.py set-target {w}"
            ));
        }
    }

    progress::update("准备 ESP-IDF 环境", None);
    let env = discover(dir, req.custom_idf_path)?;
    let vars = exported_env(&env)?;
    let mut cmd = python_command(&env);
    cmd.current_dir(dir)
        .envs(vars)
        .arg(env.idf_path.join("tools/idf.py"))
        .arg("-C")
        .arg(dir);
    if let Some(t) = wanted.as_ref().filter(|_| current.is_none()) {
        cmd.arg(format!("-DIDF_TARGET={t}"));
    }
    if req.rebuild && dir.join("build/CMakeCache.txt").is_file() {
        cmd.arg("fullclean");
    }
    cmd.arg("build");

    progress::update("编译中", None);
    static STEP: OnceLock<Regex> = OnceLock::new();
    let step = STEP.get_or_init(|| Regex::new(r"(?m)^\[(\d+)/(\d+)\]").unwrap());
    let (code, timed_out, log) = run_command_polled(&mut cmd, req.timeout_secs, "idf.py", &mut |chunk| {
        if let Some(c) = step.captures_iter(chunk).last() {
            let (n, all) = (c[1].parse::<u64>().unwrap_or(0), c[2].parse::<u64>().unwrap_or(0));
            // 引导程序是独立的小工程，它的步数不代表整体进度。
            if all > 200 {
                progress::update("编译中", Some((n * 100 / all) as u8));
            }
        }
    })?;

    let (diagnostics, mut errors, warnings) = parse_gcc_clang_diagnostics(&log);
    let success = code == Some(0) && !timed_out;
    if !success {
        errors = errors.max(1);
    }
    let out = build_output(dir);
    let target = project_target(dir).or(wanted).unwrap_or_else(|| "default".into());
    let text = |p: &Option<PathBuf>| p.as_ref().filter(|_| success).map(|p| p.display().to_string());
    let summary = if success {
        "ESP-IDF 编译成功".to_owned()
    } else if timed_out {
        format!("ESP-IDF 编译超时（{} 秒）", req.timeout_secs)
    } else if diagnostics.is_empty() {
        // 环境或配置问题没有“文件:行号”，直接把工具给出的原因带上。
        let reason = log
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with("ninja failed") && !l.starts_with("See "))
            .unwrap_or("没有输出");
        format!("ESP-IDF 编译失败：{}", reason.chars().take(200).collect::<String>())
    } else {
        "ESP-IDF 编译失败".to_owned()
    };
    Ok(BuildResult {
        success,
        toolchain: "esp_idf".into(),
        project_path: root_file.display().to_string(),
        target_name: target.clone(),
        uv4_path: env.idf_path.display().to_string(),
        exit_code: code,
        timed_out,
        duration_ms: started.elapsed().as_millis() as u64,
        errors: if success { 0 } else { errors },
        warnings,
        diagnostics,
        summary_line: Some(summary),
        raw_log_tail: tail_lines(&log, 60),
        device: if target == "default" { String::new() } else { target },
        axf_path: text(&out.elf),
        hex_path: None,
        map_path: text(&out.map),
        firmware_path: text(&out.bin),
        artifact_note: (success && out.bin.is_none())
            .then(|| "编译成功，但没有找到应用固件".to_owned()),
        rtt_address: None,
        flash_limit_bytes: None,
        ram_limit_bytes: None,
    })
}

/// (偏移, 大小) 与应用烧录地址相同的分区大小，即固件体积上限。
fn partition_size_at(table: &[u8], offset: u32) -> Option<u64> {
    let word = |e: &[u8], at: usize| u32::from_le_bytes(e[at..at + 4].try_into().unwrap());
    table
        .chunks_exact(32)
        .take_while(|e| e[..2] == [0xAA, 0x50])
        .find(|e| word(e, 4) == offset)
        .map(|e| u64::from(word(e, 8)))
}

/// ESP32 的 ELF 里有大量只占地址、不占空间的段，不能套用 Cortex-M 的统计方法。
pub fn footprint(root_file: &Path) -> Option<MemoryFootprint> {
    let dir = root_file.parent()?;
    let out = build_output(dir);
    let (elf, bin) = (out.elf?, out.bin?);
    let (mut code, mut ro, mut rw, mut zi) = (0u64, 0u64, 0u64, 0u64);
    let mut iram = 0u64;
    for s in inspect_elf(&elf).ok()?.sections {
        let n = s.name.as_str();
        if n.contains("dummy") || n.contains("noload") || n.ends_with("_end") || n.contains("heap_start") {
            continue;
        }
        if n.starts_with(".flash.text") {
            code += s.size;
        } else if n.starts_with(".flash.") {
            ro += s.size;
        } else if n.starts_with(".iram0.") {
            code += s.size;
            iram += s.size;
        } else if n.starts_with(".dram0.bss") {
            zi += s.size;
        } else if n.starts_with(".dram0.") {
            rw += s.size;
        }
    }
    let limit = (|| {
        let plan = flash_plan(dir, true).ok()?;
        let table = fs::read(dir.join("build/partition_table/partition-table.bin")).ok()?;
        partition_size_at(&table, plan.app_offset)
    })();
    Some(MemoryFootprint {
        flash_used_bytes: fs::metadata(&bin).ok()?.len(),
        ram_used_bytes: iram + rw + zi,
        ro_code_bytes: code,
        ro_data_bytes: ro,
        rw_data_bytes: rw,
        zi_data_bytes: zi,
        flash_limit_bytes: limit,
        ram_limit_bytes: None,
        flash_delta_bytes: None,
        ram_delta_bytes: None,
        source: bin.display().to_string(),
    })
}

// ---------------------------------------------------------------- 烧录

#[derive(Clone, Debug, Serialize)]
pub struct FlashFile {
    pub offset: u32,
    pub path: String,
    pub size: u64,
}

#[derive(Clone, Debug)]
pub struct FlashPlan {
    pub chip: String,
    pub app: PathBuf,
    pub app_offset: u32,
    pub elf: Option<PathBuf>,
    pub files: Vec<FlashFile>,
    write_args: Vec<String>,
    build_dir: PathBuf,
}

fn hex(v: &str) -> Option<u32> {
    u32::from_str_radix(v.trim().trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

/// 只接受 IDF 会生成的参数，避免把工程目录里的任意内容当作命令行选项执行。
fn checked_write_args(v: &Value) -> Result<Vec<String>, String> {
    let args: Vec<&str> = v.as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut out = Vec::new();
    for pair in args.chunks(2) {
        let [key, value] = pair else {
            return Err("flasher_args.json 的 write_flash_args 格式无法识别".into());
        };
        let plain = value.chars().all(|c| c.is_ascii_alphanumeric());
        if !matches!(key.replace('_', "-").as_str(), "--flash-mode" | "--flash-freq" | "--flash-size") || !plain {
            return Err(format!("flasher_args.json 含有不支持的烧录参数：{key} {value}"));
        }
        out.extend([(*key).to_owned(), (*value).to_owned()]);
    }
    Ok(out)
}

/// 由 `flasher_args.json` 得出要写入的文件。`app_only` 只写应用；
/// 双 OTA 分区的工程同时重置 otadata，否则芯片可能继续启动另一个分区里的旧程序。
pub fn flash_plan(project_dir: &Path, app_only: bool) -> Result<FlashPlan, String> {
    let build_dir = project_dir.join("build");
    let doc = read_json(&build_dir.join("flasher_args.json"))
        .ok_or_else(|| "没有找到编译结果（build/flasher_args.json），请先编译".to_owned())?;
    let truthy = |v: &Value| v.as_bool() == Some(true) || v.as_str().is_some_and(|s| s.eq_ignore_ascii_case("true"));
    if doc.as_object().into_iter().flatten().any(|(_, v)| truthy(&v["encrypted"])) {
        return Err("该工程启用了 Flash 加密，写入方式与普通烧录不同，误操作可能让芯片无法启动。请使用 idf.py 的加密烧录命令".into());
    }
    let chip = doc["extra_esptool_args"]["chip"]
        .as_str()
        .and_then(idf_target_name)
        .ok_or_else(|| "flasher_args.json 中没有芯片型号，请重新编译".to_owned())?;
    let app_offset = doc["app"]["offset"]
        .as_str()
        .and_then(hex)
        .ok_or_else(|| "flasher_args.json 中没有应用固件，请重新编译".to_owned())?;
    let otadata = doc["otadata"]["offset"].as_str().and_then(hex);

    let mut files = Vec::new();
    for (off, name) in doc["flash_files"].as_object().into_iter().flatten() {
        let (Some(offset), Some(name)) = (hex(off), name.as_str()) else {
            return Err("flasher_args.json 的 flash_files 格式无法识别".into());
        };
        if app_only && offset != app_offset && Some(offset) != otadata {
            continue;
        }
        let path = build_dir.join(name);
        let size = fs::metadata(&path)
            .map_err(|_| format!("缺少编译产物 {}，请重新编译", path.display()))?
            .len();
        files.push(FlashFile { offset, path: path.display().to_string(), size });
    }
    files.sort_by_key(|f| f.offset);
    let app = files
        .iter()
        .find(|f| f.offset == app_offset)
        .map(|f| PathBuf::from(&f.path))
        .ok_or_else(|| "flasher_args.json 中没有应用固件，请重新编译".to_owned())?;
    Ok(FlashPlan {
        chip,
        app,
        app_offset,
        elf: build_output(project_dir).elf,
        files,
        write_args: checked_write_args(&doc["write_flash_args"])?,
        build_dir,
    })
}

impl FlashPlan {
    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.size).sum()
    }

    /// esptool 报告的写入地址换算成整体百分比。
    fn percent_at(&self, addr: u32) -> Option<u8> {
        let total = self.total_bytes().max(1);
        let i = self.files.iter().rposition(|f| f.offset <= addr)?;
        let before: u64 = self.files[..i].iter().map(|f| f.size).sum();
        let here = u64::from(addr - self.files[i].offset).min(self.files[i].size);
        Some(((before + here) * 100 / total) as u8)
    }

    fn arguments(&self, port: &str, baud: u32) -> Vec<String> {
        let mut args: Vec<String> = ["-m", "esptool", "--chip", &self.chip, "--port", port, "--baud"]
            .map(str::to_owned)
            .to_vec();
        args.push(baud.to_string());
        args.extend(["--before", "default_reset", "--after", "hard_reset", "write_flash"].map(str::to_owned));
        args.extend(self.write_args.iter().cloned());
        for f in &self.files {
            args.push(format!("0x{:x}", f.offset));
            args.push(f.path.clone());
        }
        args
    }
}

/// 把 esptool 的常见失败翻译成可操作的提示。
fn flash_failure(out: &str, port: &str) -> String {
    let low = out.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let hint = if has(&["permissionerror", "access is denied", "拒绝访问", "device or resource busy"]) {
        format!("{port} 被其他程序占用，请关闭 idf.py monitor、串口助手或其他 IDE 的串口窗口")
    } else if has(&["filenotfounderror", "no such file or directory", "找不到指定的文件"]) && low.contains("port") {
        format!("找不到 {port}，请检查 USB 线和串口号")
    } else if has(&["this chip is"]) {
        "接在这个串口上的芯片型号与工程不一致，请检查串口号和工程选定的芯片".into()
    } else if has(&["failed to connect", "no serial data received", "wrong boot mode"]) {
        "芯片没有进入下载模式。请按住 BOOT（GPIO0），点一下 EN / RESET，再松开 BOOT 后重试".into()
    } else if has(&["no module named esptool", "no module named 'esptool'"]) {
        "ESP-IDF 的 Python 环境中没有 esptool，请重新运行 install 脚本".into()
    } else {
        "esptool 返回失败".into()
    };
    format!("ESP32 烧录失败：{hint}\n{}", tail_lines(out.trim(), 8))
}

pub fn flash(plan: &FlashPlan, env: &IdfEnv, port: &str, baud: u32) -> Result<(), String> {
    static AT: OnceLock<Regex> = OnceLock::new();
    let at = AT.get_or_init(|| Regex::new(r"Writing at 0x([0-9a-fA-F]+)").unwrap());
    let mut cmd = python_command(env);
    cmd.current_dir(&plan.build_dir).args(plan.arguments(port, baud));
    progress::update("连接芯片", None);
    let (code, timed_out, out) = run_command_polled(&mut cmd, FLASH_TIMEOUT_SECS, "esptool", &mut |chunk| {
        if let Some(addr) = at.captures_iter(chunk).last().and_then(|c| hex(&c[1])) {
            progress::update("擦写 Flash", plan.percent_at(addr));
        }
    })?;
    if timed_out {
        return Err(format!("ESP32 烧录超时，已停止。芯片里的固件可能不完整，请重新烧录。\n{}", tail_lines(&out, 8)));
    }
    if code != Some(0) {
        return Err(flash_failure(&out, port));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Dir(PathBuf);
    impl Dir {
        fn new(tag: &str) -> Self {
            let d = std::env::temp_dir().join(format!("pd_esp_{tag}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&d);
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn put(&self, rel: &str, body: impl AsRef<[u8]>) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, body).unwrap();
            p
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const ROOT: &str = "cmake_minimum_required(VERSION 3.16)\ninclude($ENV{IDF_PATH}/tools/cmake/project.cmake)\nproject(ui)\n";

    fn built_project(tag: &str, extra: &str) -> Dir {
        let d = Dir::new(tag);
        d.put("CMakeLists.txt", ROOT);
        d.put("sdkconfig", "CONFIG_IDF_TARGET=\"esp32s3\"\n");
        d.put("build/project_description.json", r#"{"target":"esp32s3","app_elf":"ui.elf","app_bin":"ui.bin","idf_path":"/gone"}"#);
        d.put("build/ui.elf", "e");
        d.put("build/ui.bin", vec![0u8; 3000]);
        d.put("build/bootloader/bootloader.bin", vec![0u8; 500]);
        d.put("build/partition_table/partition-table.bin", vec![0u8; 400]);
        d.put("build/ota_data_initial.bin", vec![0u8; 100]);
        d.put("build/storage.bin", vec![0u8; 1000]);
        d.put(
            "build/flasher_args.json",
            format!(
                r#"{{"write_flash_args":["--flash_mode","dio","--flash_size","16MB","--flash_freq","80m"],
                "flash_files":{{"0x0":"bootloader/bootloader.bin","0x10000":"ui.bin","0x8000":"partition_table/partition-table.bin","0xd000":"ota_data_initial.bin","0x410000":"storage.bin"}},
                "app":{{"offset":"0x10000","file":"ui.bin","encrypted":"false"}},
                "otadata":{{"offset":"0xd000","file":"ota_data_initial.bin","encrypted":"false"}},
                "extra_esptool_args":{{"after":"hard_reset","before":"default_reset","stub":true,"chip":"esp32s3"}}{extra}}}"#
            ),
        );
        d
    }

    #[test]
    fn recognizes_idf_projects_but_not_plain_cmake() {
        let d = Dir::new("detect");
        let root = d.put("CMakeLists.txt", ROOT);
        let main = d.put("main/CMakeLists.txt", "idf_component_register(SRCS \"main.c\")\n");
        let plain = d.put("other/CMakeLists.txt", "project(stm32)\n# tools/cmake/project.cmake\n");
        assert_eq!(project_root_file(&main), Some(root.clone()), "选中组件时归到工程根");
        assert_eq!(project_root_file(&root), Some(root));
        assert_eq!(project_root_file(&plain), None);
        assert!(is_project(&d.0.display().to_string()));
        for (raw, want) in [("ESP32-S3", Some("esp32s3")), ("ESP32-S3-WROOM-1", Some("esp32s3")), ("esp32", Some("esp32")), ("STM32F407", None)] {
            assert_eq!(idf_target_name(raw).as_deref(), want, "{raw}");
        }
    }

    #[test]
    fn plans_full_and_app_only_flash() {
        let d = built_project("plan", "");
        let full = flash_plan(&d.0, false).unwrap();
        let offsets = |p: &FlashPlan| p.files.iter().map(|f| f.offset).collect::<Vec<_>>();
        assert_eq!(offsets(&full), [0x0, 0x8000, 0xd000, 0x10000, 0x410000]);
        assert_eq!((full.chip.as_str(), full.total_bytes()), ("esp32s3", 5000));
        assert_eq!(full.percent_at(0x0), Some(0));
        assert_eq!(full.percent_at(0x10000 + 1500), Some(50));
        assert_eq!(full.percent_at(0x410000 + 9999), Some(100));
        let args = full.arguments("COM7", 460800).join(" ");
        assert!(args.starts_with("-m esptool --chip esp32s3 --port COM7 --baud 460800 --before default_reset --after hard_reset write_flash --flash_mode dio"), "{args}");

        // 双 OTA 工程只烧应用时要一并重置 otadata。
        assert_eq!(offsets(&flash_plan(&d.0, true).unwrap()), [0xd000, 0x10000]);

        fs::remove_file(d.0.join("build/storage.bin")).unwrap();
        assert!(flash_plan(&d.0, false).unwrap_err().contains("storage.bin"));
        assert!(flash_plan(&d.0, true).is_ok());
    }

    #[test]
    fn refuses_encrypted_projects_and_unknown_arguments() {
        let d = built_project("enc", r#","bootloader":{"offset":"0x0","file":"bootloader/bootloader.bin","encrypted":"true"}"#);
        assert!(flash_plan(&d.0, false).unwrap_err().contains("加密"));
        assert!(checked_write_args(&serde_json::json!(["--flash_mode", "dio", "--erase-all", "x"])).is_err());
        assert!(checked_write_args(&serde_json::json!(["--flash_mode"])).is_err());
    }

    #[test]
    fn finds_idf_from_installers_and_matches_python_version() {
        let d = Dir::new("env");
        let make_idf = |rel: &str, minor: u32| {
            d.put(&format!("{rel}/tools/idf.py"), "");
            d.put(&format!("{rel}/tools/idf_tools.py"), "");
            d.put(&format!("{rel}/tools/cmake/version.cmake"), format!("set(IDF_VERSION_MAJOR 5)\nset(IDF_VERSION_MINOR {minor})\n"));
            d.0.join(rel)
        };
        let (v51, v53) = (make_idf("fw/v5.1", 1), make_idf("fw/v5.3", 3));
        let py51 = d.put("t/python_env/idf5.1_py3.11_env/bin/python", "");
        let py53 = d.put("t/python_env/idf5.3_py3.11_env/bin/python", "");
        let tools = [d.0.join("t")];
        let proj = d.0.join("proj");
        fs::create_dir_all(&proj).unwrap();

        assert!(discover_with(&proj, None, None, &tools).unwrap_err().contains("没有找到 ESP-IDF"));
        let got = discover_with(&proj, None, Some(v51.clone()), &tools).unwrap();
        assert_eq!((got.idf_path, got.python), (v51.clone(), py51));

        // 登记文件里选中的版本优先。
        let esc = |p: &Path| serde_json::to_string(&p.display().to_string()).unwrap();
        d.put("t/esp_idf.json", format!(
            r#"{{"idfSelectedId":"b","idfInstalled":{{"a":{{"path":{}}},"b":{{"path":{},"python":{}}}}}}}"#,
            esc(&v51), esc(&v53), esc(&py53)
        ));
        assert_eq!(discover_with(&proj, None, None, &tools).unwrap().python, py53);
        // 工程上次用哪个版本编译，就继续用哪个。
        fs::create_dir_all(proj.join("build")).unwrap();
        fs::write(proj.join("build/project_description.json"), format!(r#"{{"idf_path":{}}}"#, esc(&v51))).unwrap();
        assert_eq!(discover_with(&proj, None, None, &tools).unwrap().idf_path, v51);
        assert!(discover_with(&proj, Some("/nope"), None, &tools).is_err(), "手动指定错误时不能悄悄换一个");

        // 新版安装管理器的数组格式。
        fs::remove_file(d.0.join("t/esp_idf.json")).unwrap();
        d.put("t/tools/eim_idf.json", format!(
            r#"{{"idfSelectedId":"x","idfInstalled":[{{"id":"x","path":{},"python":{},"idfToolsPath":"/tp"}}]}}"#,
            esc(&v53), esc(&py53)
        ));
        fs::remove_dir_all(proj.join("build")).unwrap();
        let eim = discover_with(&proj, None, None, &tools).unwrap();
        assert_eq!((eim.idf_path, eim.tools_path), (v53, Some("/tp".into())));
    }

    #[test]
    fn parses_exported_environment_and_partition_limit() {
        let vars = parse_export("PATH=C:\\a;C:\\b;%PATH%\r\nIDF_X=1\r\nnot a var\r\n", "C:\\win");
        assert_eq!(vars, [("PATH".to_owned(), "C:\\a;C:\\b;C:\\win".to_owned()), ("IDF_X".into(), "1".into())]);
        let mut entry = vec![0xAA, 0x50, 0, 0];
        entry.extend(0x10000u32.to_le_bytes());
        entry.extend(0x300000u32.to_le_bytes());
        entry.resize(32, 0);
        assert_eq!(partition_size_at(&entry, 0x10000), Some(0x300000));
        assert_eq!(partition_size_at(&entry, 0x20000), None);
    }

    #[test]
    fn explains_common_flash_failures() {
        for (out, want) in [
            ("could not open port 'COM7': PermissionError(13, 'Access is denied.')", "占用"),
            ("Could not open COM9, the port doesn't exist: FileNotFoundError", "找不到 COM7"),
            ("A fatal error occurred: Failed to connect to ESP32-S3: No serial data received.", "BOOT"),
            ("A fatal error occurred: This chip is ESP32-C3 not ESP32-S3. Wrong --chip argument?", "不一致"),
        ] {
            let msg = flash_failure(out, "COM7");
            assert!(msg.contains(want), "{msg}");
        }
    }
}
