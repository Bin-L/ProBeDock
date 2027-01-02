use crate::discover::{discover_environment, discover_tooling, ToolingDiscovery};
use crate::elf::resolve_rtt_address;
use crate::espidf;
use crate::keil::{
    hex_is_current,
    build_uvprojx, inspect_uvprojx, normalize_jlink_device, parse_keil_build_log,
    run_command_captured, BuildDiagnostic, BuildResult,
};
use regex::Regex;
use roxmltree::Document;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    KeilUvprojx,
    KeilUvmpw,
    Cmake,
    Cbuild,
    Iar,
    Cargo,
    EspIdf,
    Custom,
}

impl ProjectKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::KeilUvprojx => "keil",
            Self::KeilUvmpw => "keil_uvmpw",
            Self::Cmake => "cmake",
            Self::Cbuild => "cbuild",
            Self::Iar => "iar",
            Self::Cargo => "cargo",
            Self::EspIdf => "esp_idf",
            Self::Custom => "custom",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct GenericTargetInfo {
    pub name: String,
    pub device: Option<String>,
    pub firmware_path: Option<String>,
    pub elf_path: Option<String>,
    pub hex_path: Option<String>,
    pub map_path: Option<String>,
    pub rtt_address: Option<String>,
    pub flash_limit_bytes: Option<u64>,
    pub ram_limit_bytes: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct UnifiedProjectInfo {
    pub kind: String,
    pub project_path: String,
    pub project_dir: String,
    pub targets: Vec<GenericTargetInfo>,
    pub presets: Vec<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BuildRequest<'a> {
    pub project_path: Option<&'a str>,
    pub toolchain: Option<&'a str>,
    pub target_name: Option<&'a str>,
    pub rebuild: bool,
    pub timeout_secs: u64,
    pub custom_uv4_path: Option<&'a str>,
    pub custom_build_cmd: Option<&'a str>,
    pub custom_firmware_path: Option<&'a str>,
    pub device_hint: Option<&'a str>,
    pub custom_idf_path: Option<&'a str>,
}

pub fn detect_project_kind(
    raw_path: Option<&str>,
    toolchain_override: Option<&str>,
    custom_build_cmd: Option<&str>,
) -> Result<(ProjectKind, PathBuf), String> {
    let ov = toolchain_override
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
        .map(str::to_ascii_lowercase);

    if ov.as_deref() == Some("custom") {
        let dir = raw_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let dir = if dir.is_file() {
            dir.parent().unwrap_or(Path::new(".")).to_path_buf()
        } else {
            dir
        };
        return Ok((ProjectKind::Custom, dir));
    }

    let path_str = raw_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            if custom_build_cmd
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
            {
                return String::new();
            }
            "未指定工程路径（支持 .uvprojx / .uvmpw / CMakeLists.txt / *.csolution.yml / *.ewp / Cargo.toml 或工程目录）".to_owned()
        });

    let p = match path_str {
        Ok(s) => PathBuf::from(s),
        Err(msg) => {
            if msg.is_empty() {
                return Ok((ProjectKind::Custom, PathBuf::from(".")));
            }
            return Err(msg);
        }
    };

    if p.is_file() {
        return classify_project_file(&p);
    }

    if p.is_dir() {
        if let Some(kind_name) = ov.as_deref() {
            if let Some(found) = find_matching_in_dir(&p, kind_name) {
                return Ok(found);
            }
        }
        // Auto scan order inside directory: uvprojx -> uvmpw -> CMakeLists.txt (ESP-IDF / plain) -> csolution.yml -> ewp -> Cargo.toml
        for candidate_kind in ["keil", "keil_uvmpw", "esp_idf", "cmake", "cbuild", "iar", "cargo"] {
            if let Some(found) = find_matching_in_dir(&p, candidate_kind) {
                return Ok(found);
            }
        }
        if custom_build_cmd
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
        {
            return Ok((ProjectKind::Custom, p));
        }
        return Err(format!(
            "在目录 {} 中未找到支持的工程文件（.uvprojx/.uvmpw/CMakeLists.txt/*.csolution.yml/*.ewp/Cargo.toml）",
            p.display()
        ));
    }

    if custom_build_cmd
        .map(str::trim)
        .is_some_and(|s| !s.is_empty())
    {
        return Ok((ProjectKind::Custom, p));
    }

    Err(format!("工程路径不存在：{}", p.display()))
}

fn classify_project_file(p: &Path) -> Result<(ProjectKind, PathBuf), String> {
    let fname = p
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let kind = if ext == "uvprojx" || ext == "uvproj" {
        ProjectKind::KeilUvprojx
    } else if ext == "uvmpw" {
        ProjectKind::KeilUvmpw
    } else if fname == "cmakelists.txt" {
        if let Some(root) = espidf::project_root_file(p) {
            return Ok((ProjectKind::EspIdf, root));
        }
        ProjectKind::Cmake
    } else if fname.ends_with(".csolution.yml")
        || fname.ends_with(".csolution.yaml")
        || fname.ends_with(".cproject.yml")
        || fname.ends_with(".cproject.yaml")
    {
        ProjectKind::Cbuild
    } else if ext == "ewp" || ext == "eww" {
        ProjectKind::Iar
    } else if fname == "cargo.toml" {
        ProjectKind::Cargo
    } else {
        return Err(format!("不支持的工程文件类型：{}", p.display()));
    };
    Ok((kind, p.to_path_buf()))
}

fn find_matching_in_dir(dir: &Path, kind_name: &str) -> Option<(ProjectKind, PathBuf)> {
    let entries = fs::read_dir(dir).ok()?;
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    for p in files {
        if let Ok((k, path)) = classify_project_file(&p) {
            let matches = match kind_name {
                "keil" | "keil_uvprojx" => k == ProjectKind::KeilUvprojx,
                "keil_uvmpw" | "uvmpw" => k == ProjectKind::KeilUvmpw,
                "cmake" | "gcc" | "arm-gcc" => k == ProjectKind::Cmake,
                "cbuild" | "cmsis" => k == ProjectKind::Cbuild,
                "iar" => k == ProjectKind::Iar,
                "esp_idf" | "esp-idf" | "idf" => k == ProjectKind::EspIdf,
                "cargo" | "rust" => k == ProjectKind::Cargo,
                _ => false,
            };
            if matches {
                return Some((k, path));
            }
        }
    }
    None
}

pub fn parse_uvmpw_projects(path: &Path) -> Result<Vec<PathBuf>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("读取 .uvmpw 文件失败 ({}): {e}", path.display()))?;
    let doc =
        Document::parse(&raw).map_err(|e| format!("解析 .uvmpw XML 失败 ({}): {e}", path.display()))?;
    let base_dir = path.parent().unwrap_or(Path::new("."));
    let mut projects = Vec::new();
    for node in doc.descendants().filter(|n| n.has_tag_name("PathAndName")) {
        if let Some(txt) = node.text().map(str::trim).filter(|s| !s.is_empty()) {
            let norm = txt.replace('\\', std::path::MAIN_SEPARATOR_STR);
            let p = PathBuf::from(norm);
            let full = if p.is_absolute() { p } else { base_dir.join(p) };
            projects.push(full);
        }
    }
    if projects.is_empty() {
        return Err(format!(".uvmpw 中未包含任何子工程：{}", path.display()));
    }
    Ok(projects)
}

pub fn parse_iar_ewp_configs(path: &Path) -> Result<Vec<String>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("读取 IAR 工程失败 ({}): {e}", path.display()))?;
    let doc =
        Document::parse(&raw).map_err(|e| format!("解析 IAR XML 失败 ({}): {e}", path.display()))?;
    let mut configs = Vec::new();
    for cfg in doc
        .descendants()
        .filter(|n| n.is_element() && n.has_tag_name("configuration"))
    {
        if let Some(name) = cfg
            .children()
            .find(|n| n.is_element() && n.has_tag_name("name"))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !configs.iter().any(|c: &String| c.eq_ignore_ascii_case(name)) {
                configs.push(name.to_owned());
            }
        }
    }
    if configs.is_empty() {
        configs.push("Debug".to_owned());
    }
    Ok(configs)
}

pub fn parse_cmake_presets(project_dir: &Path) -> Vec<String> {
    let mut presets = Vec::new();
    for name in ["CMakePresets.json", "CMakeUserPresets.json"] {
        let p = project_dir.join(name);
        if let Ok(raw) = fs::read_to_string(p) {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(arr) = val.get("configurePresets").and_then(|v| v.as_array()) {
                    for item in arr {
                        let hidden = item.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false);
                        if !hidden {
                            if let Some(pname) = item.get("name").and_then(|v| v.as_str()) {
                                if !presets.iter().any(|x| x == pname) {
                                    presets.push(pname.to_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    presets
}

pub fn inspect_project(
    raw_path: Option<&str>,
    toolchain_override: Option<&str>,
    custom_build_cmd: Option<&str>,
) -> Result<UnifiedProjectInfo, String> {
    let (kind, proj_path) = detect_project_kind(raw_path, toolchain_override, custom_build_cmd)?;
    let proj_dir = if proj_path.is_dir() {
        proj_path.clone()
    } else {
        proj_path
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf()
    };

    match kind {
        ProjectKind::KeilUvprojx => {
            let keil = inspect_uvprojx(&proj_path)?;
            let targets = keil
                .targets
                .into_iter()
                .map(|t| GenericTargetInfo {
                    name: t.name,
                    device: Some(t.device),
                    firmware_path: if t.hex_exists {
                        Some(t.hex_path.clone())
                    } else if t.axf_exists {
                        Some(t.axf_path.clone())
                    } else {
                        None
                    },
                    elf_path: t.axf_exists.then_some(t.axf_path),
                    hex_path: t.hex_exists.then_some(t.hex_path),
                    map_path: Path::new(&t.map_path).is_file().then_some(t.map_path),
                    rtt_address: t.rtt_address,
                    flash_limit_bytes: t.flash_limit_bytes,
                    ram_limit_bytes: t.ram_limit_bytes,
                })
                .collect();
            Ok(UnifiedProjectInfo {
                kind: kind.as_str().to_owned(),
                project_path: keil.project_path,
                project_dir: keil.project_dir,
                targets,
                presets: Vec::new(),
                notes: Vec::new(),
            })
        }
        ProjectKind::KeilUvmpw => {
            let subs = parse_uvmpw_projects(&proj_path)?;
            let mut targets = Vec::new();
            let mut notes = Vec::new();
            for sub in subs {
                match inspect_uvprojx(&sub) {
                    Ok(info) => {
                        for t in info.targets {
                            let label = format!(
                                "{}::{}",
                                sub.file_stem().and_then(|s| s.to_str()).unwrap_or("proj"),
                                t.name
                            );
                            targets.push(GenericTargetInfo {
                                name: label,
                                device: Some(t.device),
                                firmware_path: if t.hex_exists {
                                    Some(t.hex_path.clone())
                                } else if t.axf_exists {
                                    Some(t.axf_path.clone())
                                } else {
                                    None
                                },
                                elf_path: t.axf_exists.then_some(t.axf_path),
                                hex_path: t.hex_exists.then_some(t.hex_path),
                                map_path: Path::new(&t.map_path).is_file().then_some(t.map_path),
                                rtt_address: t.rtt_address,
                                flash_limit_bytes: t.flash_limit_bytes,
                                ram_limit_bytes: t.ram_limit_bytes,
                            });
                        }
                    }
                    Err(e) => notes.push(format!("跳过子工程 {}：{e}", sub.display())),
                }
            }
            Ok(UnifiedProjectInfo {
                kind: kind.as_str().to_owned(),
                project_path: proj_path.display().to_string(),
                project_dir: proj_dir.display().to_string(),
                targets,
                presets: Vec::new(),
                notes,
            })
        }
        ProjectKind::Cmake => {
            let presets = parse_cmake_presets(&proj_dir);
            let build_dir =
                locate_cmake_build_dir(&proj_dir, presets.first().map(String::as_str));
            let execs = parse_cmake_file_api_executables(&cmake_reply_dir(&build_dir));
            let targets = if execs.is_empty() {
                vec![GenericTargetInfo {
                    name: presets
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "default".to_owned()),
                    device: None,
                    firmware_path: None,
                    elf_path: None,
                    hex_path: None,
                    map_path: None,
                    rtt_address: None,
                    flash_limit_bytes: None,
                    ram_limit_bytes: None,
                }]
            } else {
                execs
                    .into_iter()
                    .map(|CmakeExecutable { name, path: elf }| {
                        let hex =
                            sibling_with_ext(&elf, "hex").filter(|p| hex_is_current(p, &elf));
                        let map = sibling_with_ext(&elf, "map").filter(|p| p.is_file());
                        let rtt = resolve_rtt_address(Some(&elf), map.as_deref())
                            .map(|a| format!("0x{a:08X}"));
                        GenericTargetInfo {
                            name,
                            device: None,
                            firmware_path: Some(
                                hex.as_ref()
                                    .unwrap_or(&elf)
                                    .display()
                                    .to_string(),
                            ),
                            elf_path: elf.is_file().then(|| elf.display().to_string()),
                            hex_path: hex.map(|p| p.display().to_string()),
                            map_path: map.map(|p| p.display().to_string()),
                            rtt_address: rtt,
                            flash_limit_bytes: None,
                            ram_limit_bytes: None,
                        }
                    })
                    .collect()
            };
            Ok(UnifiedProjectInfo {
                kind: kind.as_str().to_owned(),
                project_path: proj_path.display().to_string(),
                project_dir: proj_dir.display().to_string(),
                targets,
                presets,
                notes: Vec::new(),
            })
        }
        ProjectKind::Cbuild => Ok(UnifiedProjectInfo {
            kind: kind.as_str().to_owned(),
            project_path: proj_path.display().to_string(),
            project_dir: proj_dir.display().to_string(),
            targets: vec![GenericTargetInfo {
                name: "default".to_owned(),
                device: None,
                firmware_path: None,
                elf_path: None,
                hex_path: None,
                map_path: None,
                rtt_address: None,
                flash_limit_bytes: None,
                ram_limit_bytes: None,
            }],
            presets: Vec::new(),
            notes: vec!["CMSIS-Toolbox csolution/cproject 工程".to_owned()],
        }),
        ProjectKind::Iar => {
            let cfgs = if proj_path
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ewp"))
            {
                parse_iar_ewp_configs(&proj_path)?
            } else {
                vec!["Debug".to_owned(), "Release".to_owned()]
            };
            let targets = cfgs
                .into_iter()
                .map(|c| GenericTargetInfo {
                    name: c,
                    device: None,
                    firmware_path: None,
                    elf_path: None,
                    hex_path: None,
                    map_path: None,
                    rtt_address: None,
                    flash_limit_bytes: None,
                    ram_limit_bytes: None,
                })
                .collect();
            Ok(UnifiedProjectInfo {
                kind: kind.as_str().to_owned(),
                project_path: proj_path.display().to_string(),
                project_dir: proj_dir.display().to_string(),
                targets,
                presets: Vec::new(),
                notes: Vec::new(),
            })
        }
        ProjectKind::Cargo => Ok(UnifiedProjectInfo {
            kind: kind.as_str().to_owned(),
            project_path: proj_path.display().to_string(),
            project_dir: proj_dir.display().to_string(),
            targets: vec![
                GenericTargetInfo {
                    name: "debug".to_owned(),
                    device: None,
                    firmware_path: None,
                    elf_path: None,
                    hex_path: None,
                    map_path: None,
                    rtt_address: None,
                    flash_limit_bytes: None,
                    ram_limit_bytes: None,
                },
                GenericTargetInfo {
                    name: "release".to_owned(),
                    device: None,
                    firmware_path: None,
                    elf_path: None,
                    hex_path: None,
                    map_path: None,
                    rtt_address: None,
                    flash_limit_bytes: None,
                    ram_limit_bytes: None,
                },
            ],
            presets: Vec::new(),
            notes: vec!["Rust Embedded Cargo 工程".to_owned()],
        }),
        ProjectKind::EspIdf => Ok(espidf::inspect(&proj_path)),
        ProjectKind::Custom => Ok(UnifiedProjectInfo {
            kind: kind.as_str().to_owned(),
            project_path: proj_path.display().to_string(),
            project_dir: proj_dir.display().to_string(),
            targets: vec![GenericTargetInfo {
                name: "custom".to_owned(),
                device: None,
                firmware_path: custom_build_cmd.map(|_| String::new()).filter(|s| !s.is_empty()),
                elf_path: None,
                hex_path: None,
                map_path: None,
                rtt_address: None,
                flash_limit_bytes: None,
                ram_limit_bytes: None,
            }],
            presets: Vec::new(),
            notes: vec!["自定义构建命令模式".to_owned()],
        }),
    }
}

pub fn build_project(req: BuildRequest<'_>) -> Result<BuildResult, String> {
    let (kind, proj_path) =
        detect_project_kind(req.project_path, req.toolchain, req.custom_build_cmd)?;
    if kind == ProjectKind::EspIdf {
        return espidf::build(&proj_path, &req);
    }
    let tooling = discover_tooling();
    match kind {
        ProjectKind::KeilUvprojx => build_uvprojx(
            req.custom_uv4_path,
            &proj_path,
            req.target_name,
            req.rebuild,
            req.timeout_secs,
        ),
        ProjectKind::KeilUvmpw => build_uvmpw(&proj_path, &req),
        ProjectKind::Cmake => build_cmake(&proj_path, &req, &tooling),
        ProjectKind::Cbuild => build_cbuild(&proj_path, &req, &tooling),
        ProjectKind::Iar => build_iar(&proj_path, &req, &tooling),
        ProjectKind::Cargo => build_cargo(&proj_path, &req, &tooling),
        ProjectKind::EspIdf => unreachable!("handled above"),
        ProjectKind::Custom => build_custom(&proj_path, &req, &tooling),
    }
}

fn build_uvmpw(uvmpw_path: &Path, req: &BuildRequest<'_>) -> Result<BuildResult, String> {
    let started = Instant::now();
    let subs = parse_uvmpw_projects(uvmpw_path)?;
    let target_filter = req.target_name.map(str::trim).filter(|s| !s.is_empty());

    let mut selected_subs: Vec<(PathBuf, Option<String>)> = Vec::new();
    if let Some(tf) = target_filter {
        if let Some((proj_part, tgt_part)) = tf.split_once("::") {
            for s in &subs {
                if s.file_stem()
                    .and_then(|x| x.to_str())
                    .is_some_and(|x| x.eq_ignore_ascii_case(proj_part))
                {
                    selected_subs.push((s.clone(), Some(tgt_part.to_owned())));
                }
            }
        } else {
            selected_subs.push((subs[0].clone(), Some(tf.to_owned())));
        }
    }
    if selected_subs.is_empty() {
        for s in subs {
            selected_subs.push((s, None));
        }
    }

    let mut all_diags = Vec::new();
    let mut total_errors = 0u32;
    let mut total_warnings = 0u32;
    let mut all_success = true;
    let mut last_result: Option<BuildResult> = None;

    for (sub_path, sub_target) in selected_subs {
        let r = build_uvprojx(
            req.custom_uv4_path,
            &sub_path,
            sub_target.as_deref(),
            req.rebuild,
            req.timeout_secs,
        )?;
        all_success &= r.success;
        total_errors = total_errors.saturating_add(r.errors);
        total_warnings = total_warnings.saturating_add(r.warnings);
        all_diags.extend(r.diagnostics.clone());
        let stopped_early = !r.success;
        last_result = Some(r);
        if stopped_early {
            break;
        }
    }

    let mut final_res = last_result.ok_or_else(|| "多工程工作区未执行任何编译".to_owned())?;
    final_res.toolchain = "keil_uvmpw".to_owned();
    final_res.project_path = uvmpw_path.display().to_string();
    final_res.success = all_success;
    final_res.errors = total_errors;
    final_res.warnings = total_warnings;
    final_res.diagnostics = all_diags;
    final_res.duration_ms = started.elapsed().as_millis() as u64;
    Ok(final_res)
}

fn augmented_path_env(tooling: &ToolingDiscovery, custom_uv4: Option<&str>) -> OsString {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for exe_opt in [
        tooling.cmake_path.as_deref(),
        tooling.ninja_path.as_deref(),
        tooling.arm_gcc_path.as_deref(),
        tooling.iarbuild_path.as_deref(),
        tooling.cargo_path.as_deref(),
        tooling.cbuild_path.as_deref(),
    ] {
        if let Some(exe) = exe_opt {
            if let Some(parent) = Path::new(exe).parent() {
                if !dirs.iter().any(|d| d == parent) {
                    dirs.push(parent.to_path_buf());
                }
            }
        }
    }
    let keil = discover_environment(None, custom_uv4).keil;
    if let Some(uv4) = keil.uv4_path {
        if let Some(p) = Path::new(&uv4).parent() {
            dirs.push(p.to_path_buf());
        }
    }
    if let Some(orig) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&orig));
    }
    std::env::join_paths(dirs).unwrap_or_default()
}

fn cmake_reply_dir(build_dir: &Path) -> PathBuf {
    build_dir.join(".cmake").join("api").join("v1").join("reply")
}

/// 读取 preset（含 inherits 继承链）声明的 binaryDir。含无法展开的宏时返回 None，走常规探测。
fn cmake_preset_binary_dir(project_dir: &Path, preset: &str) -> Option<PathBuf> {
    let mut all: BTreeMap<String, Value> = BTreeMap::new();
    for file in ["CMakePresets.json", "CMakeUserPresets.json"] {
        let Ok(raw) = fs::read_to_string(project_dir.join(file)) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        for item in val["configurePresets"].as_array().into_iter().flatten() {
            if let Some(name) = item["name"].as_str() {
                all.insert(name.to_owned(), item.clone());
            }
        }
    }
    fn lookup(all: &BTreeMap<String, Value>, name: &str, depth: u8) -> Option<String> {
        let item = all.get(name)?;
        if let Some(dir) = item["binaryDir"].as_str() {
            return Some(dir.to_owned());
        }
        if depth >= 8 {
            return None;
        }
        match &item["inherits"] {
            Value::String(parent) => lookup(all, parent, depth + 1),
            Value::Array(parents) => parents
                .iter()
                .filter_map(Value::as_str)
                .find_map(|parent| lookup(all, parent, depth + 1)),
            _ => None,
        }
    }
    let raw = lookup(&all, preset, 0)?;
    let name_of = |p: &Path| p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_owned();
    let expanded = raw
        .replace("${sourceDir}", &project_dir.display().to_string())
        .replace(
            "${sourceParentDir}",
            &project_dir.parent().unwrap_or(project_dir).display().to_string(),
        )
        .replace("${sourceDirName}", &name_of(project_dir))
        .replace("${presetName}", preset);
    if expanded.contains('$') {
        return None;
    }
    let dir = PathBuf::from(expanded);
    Some(if dir.is_absolute() { dir } else { project_dir.join(dir) })
}

fn locate_cmake_build_dir(project_dir: &Path, preset_or_dir: Option<&str>) -> PathBuf {
    if let Some(name) = preset_or_dir.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(dir) = cmake_preset_binary_dir(project_dir, name) {
            return dir;
        }
        let explicit = PathBuf::from(name);
        if explicit.is_absolute() || explicit.join("CMakeCache.txt").is_file() {
            return explicit;
        }
        let preset_build = project_dir.join("build").join(name);
        if preset_build.join("CMakeCache.txt").is_file() {
            return preset_build;
        }
    }
    for rel in ["build", "build/Debug", "build/Release", "cmake-build-debug"] {
        let cand = project_dir.join(rel);
        if cand.join("CMakeCache.txt").is_file() {
            return cand;
        }
    }
    project_dir.join("build")
}

fn ensure_cmake_file_api_query(build_dir: &Path) {
    let query_dir = build_dir
        .join(".cmake")
        .join("api")
        .join("v1")
        .join("query")
        .join("client-tracebench");
    if fs::create_dir_all(&query_dir).is_ok() {
        let _ = fs::write(query_dir.join("codemodel-v2"), b"");
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmakeExecutable {
    pub name: String,
    pub path: PathBuf,
}

/// 拆分 CMake 的 target_name：支持 `preset`、`目标名` 以及 `preset::目标名`。
fn split_cmake_target(raw: Option<&str>, presets: &[String]) -> (Option<String>, Option<String>) {
    let first = presets.first().cloned();
    let Some(t) = raw
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
    else {
        return (first, None);
    };
    if let Some((preset, exec)) = t.split_once("::") {
        return (Some(preset.to_owned()), Some(exec.to_owned()));
    }
    if presets.iter().any(|p| p == t) {
        (Some(t.to_owned()), None)
    } else {
        (first, Some(t.to_owned()))
    }
}

/// 从 CMake 可执行目标里选出唯一产物。多个候选且未指明时不猜测，返回说明文字。
fn select_cmake_artifact(
    execs: &[CmakeExecutable],
    wanted: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let built: Vec<&CmakeExecutable> = execs.iter().filter(|e| e.path.is_file()).collect();
    let newest = |list: &[&CmakeExecutable]| {
        list.iter()
            .max_by_key(|e| fs::metadata(&e.path).and_then(|m| m.modified()).ok())
            .map(|e| e.path.clone())
    };
    if let Some(w) = wanted {
        let hits: Vec<&CmakeExecutable> = built
            .iter()
            .copied()
            .filter(|e| {
                e.name.eq_ignore_ascii_case(w)
                    || e.path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|s| s.eq_ignore_ascii_case(w))
            })
            .collect();
        if !hits.is_empty() {
            return Ok(newest(&hits));
        }
        return Err(format!("CMake 目标 `{w}` 没有生成可执行固件"));
    }
    let names: BTreeSet<&str> = built.iter().map(|e| e.name.as_str()).collect();
    if names.len() > 1 {
        return Err(format!(
            "工程包含多个可执行目标，请在 target_name 中指定其一（可写成 preset::目标名）：{}",
            names.into_iter().collect::<Vec<_>>().join(", ")
        ));
    }
    Ok(newest(&built))
}

/// 增量编译没有重新链接时，产物的修改时间早于本次编译。此时在工程目录里查找已有产物；
/// 只有能唯一确定（或能按配置名筛出唯一一个）时才采用，否则交给用户指定。
fn find_existing_artifact(
    root: &Path,
    exts: &[&str],
    config: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    let mut hits = find_recent_binaries(root, SystemTime::UNIX_EPOCH, exts);
    if let Some(cfg) = config
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("default"))
    {
        let tokens: Vec<&str> = cfg.split(['.', '+']).filter(|t| !t.is_empty()).collect();
        hits.retain(|p| {
            let rel = p.strip_prefix(root).unwrap_or(p);
            let parts: Vec<String> = rel
                .iter()
                .map(|c| c.to_string_lossy().to_ascii_lowercase())
                .collect();
            tokens.iter().all(|t| {
                let t = t.to_ascii_lowercase();
                parts
                    .iter()
                    .any(|part| *part == t || part.split('.').next() == Some(t.as_str()))
            })
        });
    }
    match hits.len() {
        0 => Ok(None),
        1 => Ok(hits.pop()),
        _ => Err(format!(
            "本次编译没有更新产物，且工程内存在多个候选固件，请指定目标/配置名，或显式传入 firmware_path：{}",
            hits.iter()
                .take(6)
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn locate_artifact(
    root: &Path,
    started_wall: SystemTime,
    exts: &[&str],
    config: Option<&str>,
) -> Result<Option<PathBuf>, String> {
    match find_recent_binaries(root, started_wall, exts).into_iter().next() {
        Some(p) => Ok(Some(p)),
        None => find_existing_artifact(root, exts, config),
    }
}

pub fn parse_cmake_file_api_executables(reply_dir: &Path) -> Vec<CmakeExecutable> {
    let Ok(entries) = fs::read_dir(reply_dir) else {
        return Vec::new();
    };
    let mut index_files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.starts_with("index-") && n.ends_with(".json"))
        })
        .collect();
    index_files.sort();
    let Some(latest_index) = index_files.last() else {
        return Vec::new();
    };
    let Ok(index_raw) = fs::read_to_string(latest_index) else {
        return Vec::new();
    };
    let Ok(index_val) = serde_json::from_str::<Value>(&index_raw) else {
        return Vec::new();
    };
    let Some(cm_file) = index_val
        .pointer("/reply/codemodel-v2/jsonFile")
        .and_then(|v| v.as_str())
    else {
        return Vec::new();
    };
    let Ok(cm_raw) = fs::read_to_string(reply_dir.join(cm_file)) else {
        return Vec::new();
    };
    let Ok(cm_val) = serde_json::from_str::<Value>(&cm_raw) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let Some(configs) = cm_val.get("configurations").and_then(|v| v.as_array()) else {
        return out;
    };
    for cfg in configs {
        let Some(targets) = cfg.get("targets").and_then(|v| v.as_array()) else {
            continue;
        };
        for t in targets {
            let Some(tf) = t.get("jsonFile").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(traw) = fs::read_to_string(reply_dir.join(tf)) else {
                continue;
            };
            let Ok(tval) = serde_json::from_str::<Value>(&traw) else {
                continue;
            };
            let is_exec = tval
                .get("type")
                .and_then(|v| v.as_str())
                .is_some_and(|s| s == "EXECUTABLE");
            if !is_exec {
                continue;
            }
            if let Some(artifacts) = tval.get("artifacts").and_then(|v| v.as_array()) {
                for art in artifacts {
                    if let Some(rel) = art.get("path").and_then(|v| v.as_str()) {
                        let p = PathBuf::from(rel);
                        let resolved = if p.is_absolute() {
                            p
                        } else if let Some(build_root) =
                            reply_dir.ancestors().nth(5)
                        {
                            build_root.join(&p)
                        } else {
                            p
                        };
                        let name = tval["name"]
                            .as_str()
                            .map(ToOwned::to_owned)
                            .or_else(|| {
                                resolved.file_stem().and_then(|s| s.to_str()).map(ToOwned::to_owned)
                            })
                            .unwrap_or_else(|| "firmware".to_owned());
                        let exec = CmakeExecutable {
                            name,
                            path: resolved,
                        };
                        if !out.contains(&exec) {
                            out.push(exec);
                        }
                    }
                }
            }
        }
    }
    out
}

fn build_cmake(
    cmake_lists_path: &Path,
    req: &BuildRequest<'_>,
    tooling: &ToolingDiscovery,
) -> Result<BuildResult, String> {
    let started = Instant::now();
    let started_wall = SystemTime::now();
    let cmake = tooling
        .cmake_path
        .as_deref()
        .ok_or_else(|| "未检测到 cmake.exe（支持 STM32CubeCLT 内置或系统安装的 CMake）".to_owned())?;
    let project_dir = cmake_lists_path.parent().unwrap_or(Path::new("."));
    let presets = parse_cmake_presets(project_dir);
    let (selected_preset, exec_target) = split_cmake_target(req.target_name, &presets);

    let mut build_dir = locate_cmake_build_dir(project_dir, selected_preset.as_deref());
    let env_path = augmented_path_env(tooling, req.custom_uv4_path);
    let mut combined_log = String::new();

    ensure_cmake_file_api_query(&build_dir);

    let needs_configure = req.rebuild || !build_dir.join("CMakeCache.txt").is_file();
    if needs_configure {
        let mut cfg = Command::new(cmake);
        cfg.current_dir(project_dir).env("PATH", &env_path);
        if let Some(ref preset) = selected_preset {
            cfg.arg("--preset").arg(preset);
        } else {
            cfg.arg("-S").arg(project_dir).arg("-B").arg(&build_dir);
            if let Some(ninja) = tooling.ninja_path.as_deref() {
                cfg.arg("-G")
                    .arg("Ninja")
                    .arg(format!("-DCMAKE_MAKE_PROGRAM={ninja}"));
            }
            cfg.arg("-DCMAKE_EXPORT_COMPILE_COMMANDS=ON");
        }
        let (code, timed_out, out) =
            run_command_captured(&mut cfg, req.timeout_secs, "cmake configure")?;
        combined_log.push_str("=== cmake configure ===\n");
        combined_log.push_str(&out);
        if timed_out || code.unwrap_or(-1) != 0 {
            let (diags, errors, warnings) = parse_gcc_clang_diagnostics(&combined_log);
            return Ok(BuildResult {
                success: false,
                toolchain: "cmake".to_owned(),
                project_path: cmake_lists_path.display().to_string(),
                target_name: req.target_name.unwrap_or("default").to_owned(),
                uv4_path: cmake.to_owned(),
                exit_code: code,
                timed_out,
                duration_ms: started.elapsed().as_millis() as u64,
                errors: errors.max(1),
                warnings,
                diagnostics: diags,
                summary_line: Some("CMake configure 失败".to_owned()),
                raw_log_tail: tail_lines(&combined_log, 60),
                device: req.device_hint.unwrap_or("").to_owned(),
                axf_path: None,
                hex_path: None,
                map_path: None,
                firmware_path: None,
                artifact_note: None,
                rtt_address: None,
                flash_limit_bytes: None,
                ram_limit_bytes: None,
            });
        }
        // Preset might choose its own binaryDir; re-probe build_dir if cache wasn't at default.
        if !build_dir.join("CMakeCache.txt").is_file() {
            build_dir = locate_cmake_build_dir(project_dir, selected_preset.as_deref());
            ensure_cmake_file_api_query(&build_dir);
        }
    }

    let mut bld = Command::new(cmake);
    bld.current_dir(project_dir)
        .env("PATH", &env_path)
        .arg("--build")
        .arg(&build_dir)
        .arg("--parallel");
    if req.rebuild {
        bld.arg("--clean-first");
    }
    if let Some(t) = exec_target.as_deref() {
        bld.arg("--target").arg(t);
    }

    let (code, timed_out, out) = run_command_captured(&mut bld, req.timeout_secs, "cmake build")?;
    combined_log.push_str("\n=== cmake build ===\n");
    combined_log.push_str(&out);

    let (diags, errors, warnings) = parse_gcc_clang_diagnostics(&combined_log);
    let execs = parse_cmake_file_api_executables(&cmake_reply_dir(&build_dir));
    let artifact = if execs.is_empty() {
        locate_artifact(&build_dir, started_wall, &["elf", "axf"], None)
    } else {
        select_cmake_artifact(&execs, exec_target.as_deref())
    };

    finalize_generic_build(
        "cmake",
        cmake_lists_path,
        req.target_name
            .or(selected_preset.as_deref())
            .unwrap_or("default"),
        cmake,
        code,
        timed_out,
        started.elapsed(),
        diags,
        errors,
        warnings,
        &combined_log,
        artifact,
        &build_dir,
        started_wall,
        req,
    )
}

fn build_cbuild(
    sol_path: &Path,
    req: &BuildRequest<'_>,
    tooling: &ToolingDiscovery,
) -> Result<BuildResult, String> {
    let started = Instant::now();
    let started_wall = SystemTime::now();
    let cbuild = tooling
        .cbuild_path
        .as_deref()
        .ok_or_else(|| "未检测到 CMSIS-Toolbox cbuild.exe".to_owned())?;
    let project_dir = sol_path.parent().unwrap_or(Path::new("."));
    let env_path = augmented_path_env(tooling, req.custom_uv4_path);

    let mut cmd = Command::new(cbuild);
    cmd.current_dir(project_dir)
        .env("PATH", &env_path)
        .arg(sol_path);
    if req.rebuild {
        cmd.arg("--rebuild");
    }
    if let Some(t) = req
        .target_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "default")
    {
        cmd.arg("--context").arg(t);
    }

    let (code, timed_out, out) = run_command_captured(&mut cmd, req.timeout_secs, "cbuild")?;
    let (diags, errors, warnings) = parse_gcc_clang_diagnostics(&out);
    let artifact = locate_artifact(project_dir, started_wall, &["axf", "elf"], req.target_name);

    finalize_generic_build(
        "cbuild",
        sol_path,
        req.target_name.unwrap_or("default"),
        cbuild,
        code,
        timed_out,
        started.elapsed(),
        diags,
        errors,
        warnings,
        &out,
        artifact,
        project_dir,
        started_wall,
        req,
    )
}

fn build_iar(
    iar_path: &Path,
    req: &BuildRequest<'_>,
    tooling: &ToolingDiscovery,
) -> Result<BuildResult, String> {
    let started = Instant::now();
    let started_wall = SystemTime::now();
    let iarbuild = tooling
        .iarbuild_path
        .as_deref()
        .ok_or_else(|| "未检测到 IAR iarbuild.exe".to_owned())?;
    let project_dir = iar_path.parent().unwrap_or(Path::new("."));
    let cfg_name = req
        .target_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Debug");

    let mut cmd = Command::new(iarbuild);
    cmd.current_dir(project_dir)
        .arg(iar_path)
        .arg(if req.rebuild { "-build" } else { "-make" })
        .arg(cfg_name)
        .arg("-log")
        .arg("warnings");

    let (code, timed_out, out) = run_command_captured(&mut cmd, req.timeout_secs, "iarbuild")?;
    let (diags, errors, warnings) = parse_iar_diagnostics(&out);
    let artifact = locate_artifact(project_dir, started_wall, &["out", "elf"], Some(cfg_name));

    finalize_generic_build(
        "iar",
        iar_path,
        cfg_name,
        iarbuild,
        code,
        timed_out,
        started.elapsed(),
        diags,
        errors,
        warnings,
        &out,
        artifact,
        project_dir,
        started_wall,
        req,
    )
}

fn build_cargo(
    manifest_path: &Path,
    req: &BuildRequest<'_>,
    tooling: &ToolingDiscovery,
) -> Result<BuildResult, String> {
    let started = Instant::now();
    let started_wall = SystemTime::now();
    let cargo = tooling
        .cargo_path
        .as_deref()
        .ok_or_else(|| "未检测到 cargo.exe".to_owned())?;
    let project_dir = manifest_path.parent().unwrap_or(Path::new("."));
    let env_path = augmented_path_env(tooling, req.custom_uv4_path);
    let profile = req.target_name.map(str::trim).unwrap_or("debug");

    if req.rebuild {
        let mut clean = Command::new(cargo);
        clean
            .current_dir(project_dir)
            .env("PATH", &env_path)
            .arg("clean")
            .arg("--manifest-path")
            .arg(manifest_path);
        let _ = run_command_captured(&mut clean, req.timeout_secs.min(60), "cargo clean");
    }

    let mut cmd = Command::new(cargo);
    cmd.current_dir(project_dir)
        .env("PATH", &env_path)
        .arg("build")
        .arg("--manifest-path")
        .arg(manifest_path)
        .arg("--message-format=json");
    if profile.eq_ignore_ascii_case("release") {
        cmd.arg("--release");
    }

    let (code, timed_out, out) = run_command_captured(&mut cmd, req.timeout_secs, "cargo build")?;
    let (diags, errors, warnings, exec_path, text_log) = parse_cargo_json_output(&out);

    finalize_generic_build(
        "cargo",
        manifest_path,
        profile,
        cargo,
        code,
        timed_out,
        started.elapsed(),
        diags,
        errors,
        warnings,
        &text_log,
        Ok(exec_path),
        project_dir,
        started_wall,
        req,
    )
}

/// 通过系统 shell 执行用户填写的整行命令。Windows 上必须原样传递，
/// 否则带引号的路径（如 `"C:\\My Tools\\x.bat" arg`）会被二次转义而无法执行。
pub(crate) fn shell_command(line: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd.exe");
        c.raw_arg("/S /C").raw_arg(format!("\"{line}\""));
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.arg("-c").arg(line);
        c
    }
}

fn build_custom(
    work_dir: &Path,
    req: &BuildRequest<'_>,
    tooling: &ToolingDiscovery,
) -> Result<BuildResult, String> {
    let started = Instant::now();
    let started_wall = SystemTime::now();
    let custom_cmd = req
        .custom_build_cmd
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "自定义构建模式下必须在设置中填写 custom_build_cmd".to_owned())?;
    let env_path = augmented_path_env(tooling, req.custom_uv4_path);

    let mut cmd = shell_command(custom_cmd);
    cmd.current_dir(work_dir).env("PATH", &env_path);

    let (code, timed_out, out) =
        run_command_captured(&mut cmd, req.timeout_secs, "custom_build_cmd")?;

    let keil_parsed = parse_keil_build_log(&out);
    let (diags, errors, warnings) = if !keil_parsed.diagnostics.is_empty() || keil_parsed.errors > 0
    {
        (keil_parsed.diagnostics, keil_parsed.errors, keil_parsed.warnings)
    } else {
        parse_gcc_clang_diagnostics(&out)
    };

    let explicit_fw = req
        .custom_firmware_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file());

    // 只有「自定义命令」模式才用手填的固件路径作为产物；其余工具链的产物都由工程自身决定。
    let artifact = match explicit_fw {
        Some(p) => Ok(Some(p)),
        None => match locate_artifact(work_dir, started_wall, &["axf", "elf"], None) {
            Ok(None) => locate_artifact(work_dir, started_wall, &["hex", "bin"], None),
            other => other,
        },
    };

    finalize_generic_build(
        "custom",
        work_dir,
        "custom",
        custom_cmd,
        code,
        timed_out,
        started.elapsed(),
        diags,
        errors,
        warnings,
        &out,
        artifact,
        work_dir,
        started_wall,
        req,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_generic_build(
    toolchain: &str,
    project_path: &Path,
    target_name: &str,
    tool_exe: &str,
    exit_code: Option<i32>,
    timed_out: bool,
    elapsed: Duration,
    diagnostics: Vec<BuildDiagnostic>,
    errors: u32,
    warnings: u32,
    raw_log: &str,
    artifact: Result<Option<PathBuf>, String>,
    search_root: &Path,
    started_wall: SystemTime,
    req: &BuildRequest<'_>,
) -> Result<BuildResult, String> {
    let (primary, mut artifact_note) = match artifact {
        Ok(p) => (p.filter(|p| p.is_file()), None),
        Err(note) => (None, Some(note)),
    };
    let ext = primary
        .as_deref()
        .and_then(|p| p.extension())
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (elf_p, hex_p) = match ext.as_str() {
        "hex" | "ihex" => (
            primary
                .as_deref()
                .and_then(|h| ["axf", "elf"].iter().find_map(|e| sibling_with_ext(h, e)))
                .filter(|p| p.is_file()),
            primary.clone(),
        ),
        "bin" => (
            primary
                .as_deref()
                .and_then(|h| ["axf", "elf"].iter().find_map(|e| sibling_with_ext(h, e)))
                .filter(|p| p.is_file()),
            None,
        ),
        _ => {
            let hex = primary.as_deref().and_then(|elf| {
                sibling_with_ext(elf, "hex")
                    .filter(|h| hex_is_current(h, elf))
                    .or_else(|| {
                        // HEX 可能输出到别的目录；只采用本次编译新生成且唯一的那个。
                        let mut fresh = find_recent_binaries(search_root, started_wall, &["hex"]);
                        (fresh.len() == 1).then(|| fresh.remove(0))
                    })
            });
            (primary.clone(), hex)
        }
    };
    let map_p = primary
        .as_deref()
        .and_then(|e| sibling_with_ext(e, "map"))
        .filter(|p| p.is_file())
        .or_else(|| {
            let mut fresh = find_recent_binaries(search_root, started_wall, &["map"]);
            (fresh.len() == 1).then(|| fresh.remove(0))
        });

    let firmware_path = hex_p
        .as_ref()
        .or(primary.as_ref())
        .map(|p| p.display().to_string());
    let rtt_addr = resolve_rtt_address(elf_p.as_deref(), map_p.as_deref())
        .map(|a| format!("0x{a:08X}"));

    let exit_ok = exit_code == Some(0);
    // 编译是否成功只看工具链；找不到产物单独说明，不能伪装成「失败且 0 个错误」。
    let success = !timed_out && exit_ok && errors == 0;
    if success && firmware_path.is_none() && artifact_note.is_none() {
        artifact_note = Some("编译成功，但没有找到固件产物，请显式指定 firmware_path".to_owned());
    }
    let summary_line = Some(format!(
        "[{toolchain}] {} - {} error(s), {} warning(s){}",
        if success { "Build succeeded" } else { "Build failed" },
        errors,
        warnings,
        artifact_note.as_deref().map(|n| format!(" · {n}")).unwrap_or_default()
    ));

    Ok(BuildResult {
        success,
        toolchain: toolchain.to_owned(),
        project_path: project_path.display().to_string(),
        target_name: target_name.to_owned(),
        uv4_path: tool_exe.to_owned(),
        exit_code,
        timed_out,
        duration_ms: elapsed.as_millis() as u64,
        errors,
        warnings,
        diagnostics,
        summary_line,
        raw_log_tail: tail_lines(raw_log, 60),
        device: req
            .device_hint
            .map(normalize_jlink_device)
            .unwrap_or_default(),
        axf_path: elf_p.map(|p| p.display().to_string()),
        hex_path: hex_p.map(|p| p.display().to_string()),
        map_path: map_p.map(|p| p.display().to_string()),
        firmware_path,
        artifact_note,
        rtt_address: rtt_addr,
        flash_limit_bytes: None,
        ram_limit_bytes: None,
    })
}

fn sibling_with_ext(base: &Path, ext: &str) -> Option<PathBuf> {
    let mut p = base.to_path_buf();
    p.set_extension(ext);
    if p != base {
        Some(p)
    } else {
        None
    }
}

fn find_recent_binaries(root: &Path, started_wall: SystemTime, exts: &[&str]) -> Vec<PathBuf> {
    let mut hits: Vec<(SystemTime, PathBuf)> = Vec::new();
    collect_recent_recursive(root, 0, 5, started_wall, exts, &mut hits);
    hits.sort_by(|a, b| b.0.cmp(&a.0));
    hits.into_iter().map(|(_, p)| p).collect()
}

fn collect_recent_recursive(
    dir: &Path,
    depth: u8,
    max_depth: u8,
    started_wall: SystemTime,
    exts: &[&str],
    out: &mut Vec<(SystemTime, PathBuf)>,
) {
    if depth > max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            if matches!(name, ".git" | "node_modules" | "CMakeFiles") {
                continue;
            }
            collect_recent_recursive(&p, depth + 1, max_depth, started_wall, exts, out);
        } else if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
            if exts.iter().any(|e| ext.eq_ignore_ascii_case(e)) {
                if let Ok(meta) = p.metadata() {
                    if let Ok(mtime) = meta.modified() {
                        if mtime + Duration::from_secs(2) >= started_wall {
                            out.push((mtime, p));
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

pub fn parse_gcc_clang_diagnostics(log: &str) -> (Vec<BuildDiagnostic>, u32, u32) {
    let gcc_re = Regex::new(
        r"^(?P<file>(?:[A-Za-z]:)?[^:\r\n]+):(?P<line>\d+)(?::\d+)?:\s*(?:fatal\s+)?(?P<sev>error|warning|note):\s*(?P<msg>.+)$",
    )
    .expect("valid gcc regex");
    let link_err_re = Regex::new(
        r"(?i)(?:undefined reference to|multiple definition of|region `.+?' overflowed|ld(?:\.exe)?:\s*error:|arm-none-eabi-ld:.*error)",
    )
    .expect("valid ld regex");

    let mut diags = Vec::new();
    let mut errors = 0u32;
    let mut warnings = 0u32;
    let mut seen = BTreeSet::new();

    for raw in log.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(caps) = gcc_re.captures(line) {
            let sev_raw = caps.name("sev").map(|m| m.as_str()).unwrap_or("error");
            let sev = match sev_raw {
                "error" => {
                    errors += 1;
                    "error"
                }
                "warning" => {
                    warnings += 1;
                    "warning"
                }
                _ => "note",
            };
            let file = caps.name("file").map(|m| m.as_str().trim().to_owned());
            let lno = caps.name("line").and_then(|m| m.as_str().parse::<u32>().ok());
            let msg = caps
                .name("msg")
                .map(|m| m.as_str().trim().to_owned())
                .unwrap_or_default();
            let key = format!("{sev}:{file:?}:{lno:?}:{msg}");
            if diags.len() < 120 && seen.insert(key) {
                diags.push(BuildDiagnostic {
                    file,
                    line: lno,
                    severity: sev.to_owned(),
                    code: None,
                    message: msg,
                });
            }
        } else if link_err_re.is_match(line) {
            errors += 1;
            if diags.len() < 120 && seen.insert(line.to_owned()) {
                diags.push(BuildDiagnostic {
                    file: None,
                    line: None,
                    severity: "error".to_owned(),
                    code: Some("LD".to_owned()),
                    message: line.to_owned(),
                });
            }
        }
    }
    (diags, errors, warnings)
}

pub fn parse_iar_diagnostics(log: &str) -> (Vec<BuildDiagnostic>, u32, u32) {
    let iar_re = Regex::new(
        r#"^"?(?P<file>[^",\r\n]+)"?,(?P<line>\d+)\s+(?P<sev>Error|Warning|Remark)\[(?P<code>[^\]]+)\]:\s*(?P<msg>.+)$"#,
    )
    .expect("valid iar regex");
    let total_err_re = Regex::new(r"Total number of errors:\s*(\d+)").unwrap();
    let total_warn_re = Regex::new(r"Total number of warnings:\s*(\d+)").unwrap();

    let mut diags = Vec::new();
    let mut errors = 0u32;
    let mut warnings = 0u32;

    for raw in log.lines() {
        let line = raw.trim();
        if let Some(caps) = iar_re.captures(line) {
            let sev = match caps.name("sev").map(|m| m.as_str()) {
                Some("Error") => {
                    errors += 1;
                    "error"
                }
                Some("Warning") => {
                    warnings += 1;
                    "warning"
                }
                _ => "note",
            };
            diags.push(BuildDiagnostic {
                file: caps.name("file").map(|m| m.as_str().trim().to_owned()),
                line: caps.name("line").and_then(|m| m.as_str().parse().ok()),
                severity: sev.to_owned(),
                code: caps.name("code").map(|m| m.as_str().to_owned()),
                message: caps
                    .name("msg")
                    .map(|m| m.as_str().trim().to_owned())
                    .unwrap_or_default(),
            });
        } else if let Some(c) = total_err_re.captures(line) {
            if let Some(n) = c.get(1).and_then(|m| m.as_str().parse::<u32>().ok()) {
                errors = errors.max(n);
            }
        } else if let Some(c) = total_warn_re.captures(line) {
            if let Some(n) = c.get(1).and_then(|m| m.as_str().parse::<u32>().ok()) {
                warnings = warnings.max(n);
            }
        }
    }
    (diags, errors, warnings)
}

pub fn parse_cargo_json_output(
    stdout: &str,
) -> (Vec<BuildDiagnostic>, u32, u32, Option<PathBuf>, String) {
    let mut diags = Vec::new();
    let mut errors = 0u32;
    let mut warnings = 0u32;
    let mut executable = None;
    let mut rendered_lines = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            if !trimmed.is_empty() {
                rendered_lines.push(trimmed.to_owned());
            }
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            rendered_lines.push(trimmed.to_owned());
            continue;
        };
        let reason = val.get("reason").and_then(|v| v.as_str()).unwrap_or("");
        match reason {
            "compiler-message" => {
                let Some(msg) = val.get("message") else {
                    continue;
                };
                if let Some(rendered) = msg.get("rendered").and_then(|v| v.as_str()) {
                    rendered_lines.push(rendered.trim_end().to_owned());
                }
                let level = msg.get("level").and_then(|v| v.as_str()).unwrap_or("note");
                let sev = match level {
                    "error" | "error: internal compiler error" => {
                        errors += 1;
                        "error"
                    }
                    "warning" => {
                        warnings += 1;
                        "warning"
                    }
                    _ => "note",
                };
                let span = msg
                    .get("spans")
                    .and_then(|v| v.as_array())
                    .and_then(|a| {
                        a.iter()
                            .find(|s| s.get("is_primary").and_then(|b| b.as_bool()) == Some(true))
                            .or_else(|| a.first())
                    });
                let file = span
                    .and_then(|s| s.get("file_name"))
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let lno = span
                    .and_then(|s| s.get("line_start"))
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u32);
                let code = msg
                    .pointer("/code/code")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                let text = msg
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                if diags.len() < 120 {
                    diags.push(BuildDiagnostic {
                        file,
                        line: lno,
                        severity: sev.to_owned(),
                        code,
                        message: text,
                    });
                }
            }
            "compiler-artifact" => {
                if let Some(exe) = val.get("executable").and_then(|v| v.as_str()) {
                    executable = Some(PathBuf::from(exe));
                }
            }
            _ => {}
        }
    }

    (diags, errors, warnings, executable, rendered_lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gcc_and_linker_diagnostics() {
        let log = r#"
Core/Src/main.c:42:10: error: 'HAL_OKK' undeclared (first use in this function)
Core/Src/main.c:18:5: warning: unused variable 'x' [-Wunused-variable]
c:/tools/arm-none-eabi/bin/ld.exe: Core/Src/main.o: undefined reference to `foo_init'
"#;
        let (diags, errors, warnings) = parse_gcc_clang_diagnostics(log);
        assert_eq!(errors, 2);
        assert_eq!(warnings, 1);
        assert_eq!(diags.len(), 3);
        assert_eq!(diags[0].file.as_deref(), Some("Core/Src/main.c"));
        assert_eq!(diags[0].line, Some(42));
        assert_eq!(diags[2].code.as_deref(), Some("LD"));
    }

    #[test]
    fn parses_iar_diagnostics_and_totals() {
        let log = r#"
"src\drv_uart.c",88  Error[Pe020]: identifier "USART_CR1_RXNEIE" is undefined
"src\drv_uart.c",12  Warning[Pe177]: variable "tmp" was declared but never referenced
Total number of errors: 1
Total number of warnings: 1
"#;
        let (diags, errors, warnings) = parse_iar_diagnostics(log);
        assert_eq!(errors, 1);
        assert_eq!(warnings, 1);
        assert_eq!(diags[0].code.as_deref(), Some("Pe020"));
        assert_eq!(diags[0].line, Some(88));
    }

    #[test]
    fn parses_cargo_json_messages_and_executable() {
        let jsonl = r#"
{"reason":"compiler-message","package_id":"app 0.1.0","message":{"rendered":"warning: unused var","message":"unused variable `x`","code":{"code":"unused_variables"},"level":"warning","spans":[{"file_name":"src/main.rs","line_start":15,"is_primary":true}]}}
{"reason":"compiler-artifact","package_id":"app 0.1.0","executable":"target/thumbv7em-none-eabihf/release/app"}
"#;
        let (diags, errors, warnings, exe, rendered) = parse_cargo_json_output(jsonl);
        assert_eq!(errors, 0);
        assert_eq!(warnings, 1);
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].file.as_deref(), Some("src/main.rs"));
        assert_eq!(diags[0].code.as_deref(), Some("unused_variables"));
        assert_eq!(
            exe.as_deref(),
            Some(Path::new("target/thumbv7em-none-eabihf/release/app"))
        );
        assert!(rendered.contains("unused var"));
    }

    #[test]
    fn parses_uvmpw_and_cmake_file_api_in_temp_dir() {
        let root = std::env::temp_dir().join(format!("tb_build_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let reply = root
            .join("build")
            .join(".cmake")
            .join("api")
            .join("v1")
            .join("reply");
        fs::create_dir_all(&reply).unwrap();
        fs::write(root.join("CMakeLists.txt"), "cmake_minimum_required(VERSION 3.20)\n").unwrap();
        fs::write(
            root.join("ws.uvmpw"),
            r#"<?xml version="1.0"?><ProjectWorkspace><project><PathAndName>.\app\app.uvprojx</PathAndName></project></ProjectWorkspace>"#,
        )
        .unwrap();
        fs::write(
            reply.join("index-2026.json"),
            r#"{"reply":{"codemodel-v2":{"jsonFile":"codemodel-v2-1.json"}}}"#,
        )
        .unwrap();
        fs::write(
            reply.join("codemodel-v2-1.json"),
            r#"{"configurations":[{"targets":[{"jsonFile":"target-app.json"}]}]}"#,
        )
        .unwrap();
        fs::write(
            reply.join("target-app.json"),
            r#"{"type":"EXECUTABLE","artifacts":[{"path":"app.elf"}]}"#,
        )
        .unwrap();

        let (k_cm, _) =
            detect_project_kind(Some(root.to_str().unwrap()), Some("cmake"), None).unwrap();
        assert_eq!(k_cm, ProjectKind::Cmake);
        let subs = parse_uvmpw_projects(&root.join("ws.uvmpw")).unwrap();
        assert_eq!(subs.len(), 1);
        assert!(subs[0].ends_with("app.uvprojx"));

        let execs = parse_cmake_file_api_executables(&reply);
        assert_eq!(execs.len(), 1);
        assert_eq!(execs[0].name, "app");
        assert!(execs[0].path.ends_with("app.elf"));

        let _ = fs::remove_dir_all(&root);
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("pd_build_{tag}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn file(&self, rel: &str) -> PathBuf {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"x").unwrap();
            p
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn age(p: &Path, secs: u64) {
        let f = fs::File::options().write(true).open(p).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(secs)).unwrap();
    }

    fn finalize(root: &Path, artifact: Result<Option<PathBuf>, String>, fw: Option<&str>) -> BuildResult {
        let req = BuildRequest {
            project_path: None,
            toolchain: None,
            target_name: None,
            rebuild: false,
            timeout_secs: 10,
            custom_uv4_path: None,
            custom_build_cmd: None,
            custom_firmware_path: fw,
            custom_idf_path: None,
            device_hint: None,
        };
        finalize_generic_build(
            "cmake", root, "app", "cmake", Some(0), false, Duration::ZERO, Vec::new(), 0, 0, "",
            artifact, root, SystemTime::now(), &req,
        )
        .unwrap()
    }

    #[test]
    fn build_result_never_reports_firmware_of_another_project() {
        let (a, b) = (TempDir::new("proj_a"), TempDir::new("proj_b"));
        let old = a.file("A.hex").display().to_string();
        let elf = b.file("B.elf");
        let res = finalize(&b.0, Ok(Some(elf.clone())), Some(&old));
        assert_eq!(res.firmware_path, Some(elf.display().to_string()));
        assert_eq!(res.hex_path, None);
    }

    #[test]
    fn stale_hex_next_to_newer_elf_is_ignored() {
        let d = TempDir::new("stale_hex");
        let (elf, hex) = (d.file("app.elf"), d.file("app.hex"));
        age(&hex, 3600);
        let res = finalize(&d.0, Ok(Some(elf.clone())), None);
        assert_eq!(res.firmware_path, Some(elf.display().to_string()));
        age(&elf, 7200);
        let res = finalize(&d.0, Ok(Some(elf)), None);
        assert_eq!(res.firmware_path, Some(hex.display().to_string()));
    }

    #[test]
    fn incremental_build_without_relink_still_succeeds() {
        let d = TempDir::new("incremental");
        let debug = d.file("Debug/Exe/app.out");
        let release = d.file("Release/Exe/app.out");
        age(&debug, 3600);
        age(&release, 1800);
        let found = locate_artifact(&d.0, SystemTime::now(), &["out"], Some("Debug"));
        assert_eq!(found, Ok(Some(debug.clone())));
        let res = finalize(&d.0, found, None);
        assert!(res.success);
        assert_eq!(res.firmware_path.map(PathBuf::from), Some(debug));

        // 无法唯一确定时：编译仍算成功，但不猜固件。
        let ambiguous = locate_artifact(&d.0, SystemTime::now(), &["out"], None);
        let res = finalize(&d.0, ambiguous, None);
        assert!(res.success && res.firmware_path.is_none());
        assert!(res.artifact_note.unwrap().contains("多个候选"));
    }

    #[test]
    fn cmake_picks_requested_executable_and_preset_binary_dir() {
        let d = TempDir::new("cmake_sel");
        let exec = |n: &str| CmakeExecutable {
            name: n.into(),
            path: d.file(&format!("{n}.elf")),
        };
        let execs = [exec("bootloader"), exec("app")];
        assert_eq!(select_cmake_artifact(&execs, Some("app")), Ok(Some(execs[1].path.clone())));
        assert!(select_cmake_artifact(&execs, None).unwrap_err().contains("app, bootloader"));
        assert_eq!(select_cmake_artifact(&execs[..1], None), Ok(Some(execs[0].path.clone())));

        let presets = ["Debug".to_owned(), "Release".to_owned()];
        let split = |t| split_cmake_target(t, &presets);
        assert_eq!(split(Some("Release")), (Some("Release".into()), None));
        assert_eq!(split(Some("app")), (Some("Debug".into()), Some("app".into())));
        assert_eq!(split(Some("Release::app")), (Some("Release".into()), Some("app".into())));

        fs::write(
            d.0.join("CMakePresets.json"),
            r#"{"configurePresets":[
                {"name":"base","hidden":true,"binaryDir":"${sourceDir}/out/${presetName}"},
                {"name":"Release","inherits":["base"]},
                {"name":"Env","binaryDir":"$env{X}/b"}]}"#,
        )
        .unwrap();
        assert_eq!(locate_cmake_build_dir(&d.0, Some("Release")), d.0.join("out/Release"));
        assert_eq!(cmake_preset_binary_dir(&d.0, "Env"), None);
    }
}
