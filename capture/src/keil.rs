use crate::discover::{decode_windows_text, discover_keil};
use crate::elf::resolve_rtt_address;
use regex::Regex;
use roxmltree::Document;
use serde::Serialize;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Serialize)]
pub struct KeilTargetInfo {
    pub name: String,
    pub device: String,
    pub cpu_type: Option<String>,
    pub flash_limit_bytes: Option<u64>,
    pub ram_limit_bytes: Option<u64>,
    pub svd_hint: Option<String>,
    pub output_dir: String,
    pub output_name: String,
    pub listing_path: String,
    pub create_hex_file: bool,
    pub axf_path: String,
    pub hex_path: String,
    pub map_path: String,
    pub build_log_path: String,
    pub axf_exists: bool,
    pub hex_exists: bool,
    pub rtt_address: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct KeilProjectInfo {
    pub project_path: String,
    pub project_dir: String,
    pub targets: Vec<KeilTargetInfo>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BuildDiagnostic {
    pub file: Option<String>,
    pub line: Option<u32>,
    pub severity: String,
    pub code: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct BuildResult {
    pub success: bool,
    pub toolchain: String,
    pub project_path: String,
    pub target_name: String,
    pub uv4_path: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub errors: u32,
    pub warnings: u32,
    pub diagnostics: Vec<BuildDiagnostic>,
    pub summary_line: Option<String>,
    pub raw_log_tail: String,
    pub device: String,
    pub axf_path: Option<String>,
    pub hex_path: Option<String>,
    pub map_path: Option<String>,
    pub firmware_path: Option<String>,
    /// 编译通过但无法唯一确定产物时，说明原因与处理办法。
    pub artifact_note: Option<String>,
    pub rtt_address: Option<String>,
    pub flash_limit_bytes: Option<u64>,
    pub ram_limit_bytes: Option<u64>,
}

fn child_text<'a>(node: roxmltree::Node<'a, 'a>, tag: &str) -> Option<String> {
    node.children()
        .find(|n| n.is_element() && n.tag_name().name() == tag)
        .and_then(|n| n.text())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn resolve_rel_dir(base: &Path, raw: &str) -> PathBuf {
    let normalized = raw.trim().replace('\\', std::path::MAIN_SEPARATOR_STR);
    let p = PathBuf::from(&normalized);
    if p.is_absolute() {
        p
    } else {
        base.join(p)
    }
}

pub fn normalize_jlink_device(keil_device: &str) -> String {
    keil_device.trim().to_owned()
}

/// .hex 总是在 .axf/.elf 之后生成；若它更旧，说明是关闭 HEX 输出后遗留的旧固件，不能再用。
pub(crate) fn hex_is_current(hex: &Path, elf: &Path) -> bool {
    if !hex.is_file() {
        return false;
    }
    let mtime = |p: &Path| fs::metadata(p).and_then(|m| m.modified()).ok();
    match (mtime(hex), mtime(elf)) {
        (Some(h), Some(e)) => h + Duration::from_secs(2) >= e,
        _ => true,
    }
}

pub(crate) fn clean_canonical_path(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(drive) = raw.strip_prefix(r"\\?\") {
            return PathBuf::from(drive);
        }
    }
    path
}

pub fn inspect_uvprojx(project_path: &Path) -> Result<KeilProjectInfo, String> {
    if !project_path.is_file() {
        return Err(format!("Keil 工程文件不存在：{}", project_path.display()));
    }
    let abs_proj = clean_canonical_path(
        fs::canonicalize(project_path).unwrap_or_else(|_| project_path.to_path_buf()),
    );
    let proj_dir = abs_proj
        .parent()
        .ok_or_else(|| "无法获取工程所在目录".to_owned())?;
    let bytes = fs::read(&abs_proj)
        .map_err(|e| format!("读取 .uvprojx 失败 ({}): {e}", abs_proj.display()))?;
    let xml = decode_windows_text(&bytes);
    let doc = Document::parse(&xml)
        .map_err(|e| format!("解析 .uvprojx XML 失败 ({}): {e}", abs_proj.display()))?;

    let mut targets = Vec::new();
    for target_node in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Target")
    {
        let Some(name) = child_text(target_node, "TargetName") else {
            continue;
        };
        let common = target_node
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "TargetCommonOption");

        let device = common
            .and_then(|c| child_text(c, "Device"))
            .unwrap_or_default();
        let cpu_raw = common.and_then(|c| child_text(c, "Cpu"));
        let cpu_type = cpu_raw.as_deref().and_then(extract_cpu_type);
        let flash_limit_bytes = cpu_raw.as_deref().and_then(|s| extract_cpu_region_size(s, "IROM"));
        let ram_limit_bytes = cpu_raw.as_deref().and_then(|s| extract_cpu_region_size(s, "IRAM"));
        let svd_hint = common.and_then(|c| child_text(c, "SFDFile"));

        let output_dir_raw = common
            .and_then(|c| child_text(c, "OutputDirectory"))
            .unwrap_or_else(|| ".".into());
        let output_name = common
            .and_then(|c| child_text(c, "OutputName"))
            .unwrap_or_else(|| name.clone());
        let listing_raw = common
            .and_then(|c| child_text(c, "ListingPath"))
            .unwrap_or_else(|| output_dir_raw.clone());
        let create_hex_file = common
            .and_then(|c| child_text(c, "CreateHexFile"))
            .is_some_and(|v| v == "1");

        let out_dir = resolve_rel_dir(proj_dir, &output_dir_raw);
        let list_dir = resolve_rel_dir(proj_dir, &listing_raw);

        let axf = out_dir.join(format!("{output_name}.axf"));
        let hex = out_dir.join(format!("{output_name}.hex"));
        let map = list_dir.join(format!("{output_name}.map"));
        let build_log = out_dir.join(format!("{output_name}.build_log.htm"));
        let rtt_addr = resolve_rtt_address(Some(&axf), Some(&map));

        targets.push(KeilTargetInfo {
            name,
            device,
            cpu_type,
            flash_limit_bytes,
            ram_limit_bytes,
            svd_hint,
            output_dir: out_dir.display().to_string(),
            output_name,
            listing_path: list_dir.display().to_string(),
            create_hex_file,
            axf_exists: axf.is_file(),
            hex_exists: hex_is_current(&hex, &axf),
            axf_path: axf.display().to_string(),
            hex_path: hex.display().to_string(),
            map_path: map.display().to_string(),
            build_log_path: build_log.display().to_string(),
            rtt_address: rtt_addr.map(|a| format!("0x{a:08X}")),
        });
    }

    if targets.is_empty() {
        return Err("未在 .uvprojx 中找到有效的 <Target> 节点".into());
    }

    Ok(KeilProjectInfo {
        project_path: abs_proj.display().to_string(),
        project_dir: proj_dir.display().to_string(),
        targets,
    })
}

fn extract_cpu_type(cpu_attr: &str) -> Option<String> {
    let re = Regex::new(r#"CPUTYPE\("([^"]+)"\)"#).ok()?;
    re.captures(cpu_attr).map(|c| c[1].to_owned())
}

fn parse_hex_or_dec_u64(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else {
        s.parse::<u64>().ok()
    }
}

fn extract_cpu_region_size(cpu_attr: &str, prefix: &str) -> Option<u64> {
    // Supports both Keil formats:
    //   `IROM(0x08000000,0x100000)` -> explicit size
    //   `IROM(0x8000000-0x80FFFFF)` -> inclusive start-end range
    let pat = format!(r"(?i)\b{prefix}\(\s*(0x[0-9a-fA-F]+|\d+)\s*([-,])\s*(0x[0-9a-fA-F]+|\d+)\s*\)");
    let re = Regex::new(&pat).ok()?;
    let mut sum = 0u64;
    let mut found = false;
    for cap in re.captures_iter(cpu_attr) {
        let Some(first) = parse_hex_or_dec_u64(&cap[1]) else {
            continue;
        };
        let Some(second) = parse_hex_or_dec_u64(&cap[3]) else {
            continue;
        };
        let size = if &cap[2] == "-" {
            if second < first {
                continue;
            }
            second.saturating_sub(first).saturating_add(1)
        } else {
            second
        };
        sum = sum.saturating_add(size);
        found = true;
    }
    found.then_some(sum)
}

#[cfg(windows)]
pub(crate) struct WinJobGuard(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl WinJobGuard {
    pub(crate) fn create_and_assign(child: &std::process::Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok_info = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION) as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok_info == 0 || AssignProcessToJobObject(job, child.as_raw_handle() as _) == 0 {
                CloseHandle(job);
                return None;
            }
            Some(Self(job))
        }
    }
}

#[cfg(windows)]
impl Drop for WinJobGuard {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

pub(crate) fn wait_child_with_timeout(
    cmd: &mut Command,
    timeout_secs: u64,
    label: &str,
) -> Result<(Option<i32>, bool), String> {
    wait_child_polled(cmd, timeout_secs, label, &mut || {})
}

fn wait_child_polled(
    cmd: &mut Command,
    timeout_secs: u64,
    label: &str,
    poll: &mut dyn FnMut(),
) -> Result<(Option<i32>, bool), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("启动 {label} 失败：{e}"))?;
    #[cfg(windows)]
    let _job_guard = WinJobGuard::create_and_assign(&child);

    let deadline = Instant::now() + Duration::from_secs(timeout_secs.clamp(5, 1800));
    let mut timed_out = false;
    let exit_code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) => {
                poll();
                if Instant::now() >= deadline {
                    timed_out = true;
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(80));
            }
            Err(e) => return Err(format!("等待 {label} 退出失败：{e}")),
        }
    };
    Ok((exit_code, timed_out))
}

/// Spawn `cmd`, capturing merged stdout+stderr via a unique temporary file so large logs never
/// deadlock OS pipe buffers, and enforce timeout via `WinJobGuard`.
pub(crate) fn run_command_captured(
    cmd: &mut Command,
    timeout_secs: u64,
    label: &str,
) -> Result<(Option<i32>, bool, String), String> {
    run_command_polled(cmd, timeout_secs, label, &mut |_| {})
}

/// 同 [`run_command_captured`]，运行期间把新输出交给 `on_output`，用于显示进度。
pub(crate) fn run_command_polled(
    cmd: &mut Command,
    timeout_secs: u64,
    label: &str,
    on_output: &mut dyn FnMut(&str),
) -> Result<(Option<i32>, bool, String), String> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let out_file = std::env::temp_dir().join(format!(
        "tracebench_cmd_out_{}_{}.log",
        std::process::id(),
        seq
    ));
    let _ = fs::remove_file(&out_file);
    let stdout_file = fs::File::create(&out_file)
        .map_err(|e| format!("创建临时输出文件失败 ({}): {e}", out_file.display()))?;
    let stderr_file = stdout_file
        .try_clone()
        .map_err(|e| format!("复制输出句柄失败：{e}"))?;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file));

    let mut seen = 0u64;
    let res = wait_child_polled(cmd, timeout_secs, label, &mut || {
        let mut chunk = Vec::new();
        let read = fs::File::open(&out_file).and_then(|mut f| {
            f.seek(SeekFrom::Start(seen))?;
            f.read_to_end(&mut chunk)
        });
        if read.is_ok_and(|n| n > 0) {
            // 只交出完整的行，避免把一个地址或步数从中间截断。
            if let Some(end) = chunk.iter().rposition(|b| matches!(b, b'\n' | b'\r')) {
                seen += end as u64 + 1;
                on_output(&String::from_utf8_lossy(&chunk[..=end]));
            }
        }
    });
    let output = fs::read(&out_file)
        .map(|b| decode_windows_text(&b))
        .unwrap_or_default();
    let _ = fs::remove_file(&out_file);
    let (code, timed_out) = res?;
    Ok((code, timed_out, output))
}

pub fn build_uvprojx(
    custom_uv4: Option<&str>,
    project_path: &Path,
    target_name: Option<&str>,
    rebuild: bool,
    timeout_secs: u64,
) -> Result<BuildResult, String> {
    let keil = discover_keil(custom_uv4);
    let uv4 = keil.uv4_path.ok_or_else(|| {
        "未检测到 Keil MDK (UV4.exe)。请在连接设置中指定 UV4.exe 路径。".to_owned()
    })?;
    let info = inspect_uvprojx(project_path)?;
    let selected = match target_name.map(str::trim).filter(|s| !s.is_empty()) {
        Some(name) => info
            .targets
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| format!("工程中找不到目标：{name}"))?,
        None => &info.targets[0],
    };

    let started = Instant::now();
    let started_wall = SystemTime::now();
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let log_file = std::env::temp_dir().join(format!(
        "tracebench_keil_build_{}_{}.log",
        std::process::id(),
        seq
    ));
    let _ = fs::remove_file(&log_file);

    let mut cmd = Command::new(&uv4);
    cmd.arg("-j0")
        .arg(if rebuild { "-r" } else { "-b" })
        .arg(&info.project_path)
        .arg("-t")
        .arg(&selected.name)
        .arg("-o")
        .arg(&log_file)
        .current_dir(&info.project_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let (exit_code, timed_out) = wait_child_with_timeout(
        &mut cmd,
        timeout_secs.clamp(10, 600),
        &format!("UV4.exe ({uv4})"),
    )?;

    let raw_o_log = fs::read(&log_file)
        .map(|b| decode_windows_text(&b))
        .unwrap_or_default();
    let _ = fs::remove_file(&log_file);

    let html_log = if !raw_o_log.trim().is_empty() {
        raw_o_log
    } else {
        let log_p = Path::new(&selected.build_log_path);
        let fresh = fs::metadata(log_p)
            .and_then(|m| m.modified())
            .ok()
            .is_some_and(|mtime| mtime + Duration::from_secs(2) >= started_wall);
        if fresh {
            fs::read(log_p)
                .map(|b| strip_html_tags(&decode_windows_text(&b)))
                .unwrap_or_default()
        } else {
            String::new()
        }
    };

    let parsed = parse_keil_build_log(&html_log);
    let axf_p = PathBuf::from(&selected.axf_path);
    let hex_p = PathBuf::from(&selected.hex_path);
    let map_p = PathBuf::from(&selected.map_path);

    let axf_opt = axf_p.is_file().then(|| selected.axf_path.clone());
    let hex_opt = hex_is_current(&hex_p, &axf_p).then(|| selected.hex_path.clone());
    let map_opt = map_p.is_file().then(|| selected.map_path.clone());
    let firmware_path = hex_opt.clone().or_else(|| axf_opt.clone());
    let rtt_addr = resolve_rtt_address(
        axf_opt.as_deref().map(Path::new),
        map_opt.as_deref().map(Path::new),
    )
    .map(|a| format!("0x{a:08X}"));

    // UV4 exit codes: 0 = no errors/warnings, 1 = warnings only, >=2 = errors/project failure.
    let exit_ok = exit_code.is_some_and(|c| c <= 1);
    let success = !timed_out
        && exit_ok
        && parsed.summary_line.is_some()
        && parsed.errors == 0
        && firmware_path.is_some();

    let lines: Vec<&str> = html_log.lines().collect();
    let tail_start = lines.len().saturating_sub(60);
    let raw_log_tail = lines[tail_start..].join("\n");

    Ok(BuildResult {
        success,
        toolchain: "keil".to_owned(),
        project_path: info.project_path,
        target_name: selected.name.clone(),
        uv4_path: uv4,
        exit_code,
        timed_out,
        duration_ms: started.elapsed().as_millis() as u64,
        errors: parsed.errors,
        warnings: parsed.warnings,
        diagnostics: parsed.diagnostics,
        summary_line: parsed.summary_line,
        raw_log_tail,
        device: normalize_jlink_device(&selected.device),
        axf_path: axf_opt,
        hex_path: hex_opt,
        map_path: map_opt,
        firmware_path,
        artifact_note: None,
        rtt_address: rtt_addr,
        flash_limit_bytes: selected.flash_limit_bytes,
        ram_limit_bytes: selected.ram_limit_bytes,
    })
}

pub struct ParsedBuildLog {
    pub errors: u32,
    pub warnings: u32,
    pub summary_line: Option<String>,
    pub diagnostics: Vec<BuildDiagnostic>,
}

pub fn parse_keil_build_log(log: &str) -> ParsedBuildLog {
    let mut diagnostics = Vec::new();
    let mut errors = 0u32;
    let mut warnings = 0u32;
    let mut summary_line = None;

    let diag_re = Regex::new(
        r"(?i)^\s*(.+?)\((\d+)(?:,\d+)?\):\s*(error|warning)\s*:\s*(?:(#?[A-Z0-9_-]+):\s*)?(.*)$",
    )
    .unwrap();
    let summary_re = Regex::new(r"(?i)(\d+)\s+Error\(s\),\s*(\d+)\s+Warning\(s\)").unwrap();
    let linker_err_re =
        Regex::new(r"(?i)^\s*(?:\.\.\\|.*?:)?\s*(Error|Fatal error):\s*(L\d+[EW]?:.*)$").unwrap();

    for line in log.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(cap) = summary_re.captures(trimmed) {
            errors = cap[1].parse().unwrap_or(0);
            warnings = cap[2].parse().unwrap_or(0);
            summary_line = Some(trimmed.to_owned());
            continue;
        }
        if let Some(cap) = diag_re.captures(trimmed) {
            let sev = cap[3].to_ascii_lowercase();
            let code = cap.get(4).map(|m| m.as_str().to_owned());
            diagnostics.push(BuildDiagnostic {
                file: Some(cap[1].trim().to_owned()),
                line: cap[2].parse().ok(),
                severity: sev,
                code,
                message: cap[5].trim().to_owned(),
            });
            continue;
        }
        if let Some(cap) = linker_err_re.captures(trimmed) {
            diagnostics.push(BuildDiagnostic {
                file: None,
                line: None,
                severity: "error".into(),
                code: None,
                message: format!("{}: {}", &cap[1], cap[2].trim()),
            });
            continue;
        }
        if trimmed.starts_with("*** ") && trimmed.to_ascii_lowercase().contains("error") {
            diagnostics.push(BuildDiagnostic {
                file: None,
                line: None,
                severity: "error".into(),
                code: None,
                message: trimmed.to_owned(),
            });
        }
    }

    if summary_line.is_none() {
        errors = diagnostics
            .iter()
            .filter(|d| d.severity == "error")
            .count() as u32;
        warnings = diagnostics
            .iter()
            .filter(|d| d.severity == "warning")
            .count() as u32;
    }

    ParsedBuildLog {
        errors,
        warnings,
        summary_line,
        diagnostics,
    }
}

fn strip_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut in_tag = false;
    for ch in html.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keil_build_diagnostics_and_summary() {
        let log = r#"
Build target 'Demo'
compiling main.c...
..\Core\Src\main.c(57): error:  #20: identifier "bad_var" is undefined
..\Core\Src\main.c(12): warning: #177-D: variable "tmp" was declared but never referenced
".\Objects\Demo.axf" - 1 Error(s), 1 Warning(s).
"#;
        let parsed = parse_keil_build_log(log);
        assert_eq!(parsed.errors, 1);
        assert_eq!(parsed.warnings, 1);
        assert!(parsed.summary_line.is_some());
        assert_eq!(parsed.diagnostics.len(), 2);
        assert_eq!(parsed.diagnostics[0].file.as_deref(), Some(r"..\Core\Src\main.c"));
        assert_eq!(parsed.diagnostics[0].line, Some(57));
        assert_eq!(parsed.diagnostics[0].severity, "error");
    }

    #[test]
    fn parses_uvprojx_sample_structure_and_memory_limits() {
        let dir = std::env::temp_dir().join("tracebench_uvprojx_test");
        let _ = fs::create_dir_all(&dir);
        let proj = dir.join("Demo.uvprojx");
        fs::write(
            &proj,
            r#"<?xml version="1.0" encoding="UTF-8" standalone="no" ?>
<Project>
  <Targets>
    <Target>
      <TargetName>STM32F407</TargetName>
      <TargetOption>
        <TargetCommonOption>
          <Device>STM32F407ZGTx</Device>
          <Cpu>IROM(0x08000000,0x100000) IRAM(0x20000000,0x20000) IRAM2(0x10000000,0x10000) CPUTYPE("Cortex-M4")</Cpu>
          <SFDFile>$$Device:STM32F407ZGTx$CMSIS\SVD\STM32F40x.svd</SFDFile>
          <OutputDirectory>.\Objects\</OutputDirectory>
          <OutputName>demo_fw</OutputName>
          <CreateHexFile>1</CreateHexFile>
          <ListingPath>.\Listings\</ListingPath>
        </TargetCommonOption>
      </TargetOption>
    </Target>
  </Targets>
</Project>"#,
        )
        .unwrap();
        let info = inspect_uvprojx(&proj).unwrap();
        assert_eq!(info.targets.len(), 1);
        assert_eq!(info.targets[0].name, "STM32F407");
        assert_eq!(info.targets[0].device, "STM32F407ZGTx");
        assert_eq!(info.targets[0].cpu_type.as_deref(), Some("Cortex-M4"));
        assert_eq!(info.targets[0].flash_limit_bytes, Some(0x10_0000));
        assert_eq!(info.targets[0].ram_limit_bytes, Some(0x2_0000));
        assert_eq!(
            info.targets[0].svd_hint.as_deref(),
            Some(r"$$Device:STM32F407ZGTx$CMSIS\SVD\STM32F40x.svd")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_hyphenated_cpu_ranges_and_strips_windows_verbatim_prefix() {
        let cpu = r#"IRAM(0x20000000-0x2001BFFF) IRAM2(0x2001C000-0x2001FFFF) IROM(0x8000000-0x80FFFFF) CLOCK(25000000) FPU2 CPUTYPE("Cortex-M4") TZ"#;
        assert_eq!(extract_cpu_region_size(cpu, "IROM"), Some(0x10_0000));
        assert_eq!(extract_cpu_region_size(cpu, "IRAM"), Some(0x1_C000));

        #[cfg(windows)]
        {
            assert_eq!(
                clean_canonical_path(PathBuf::from(r"\\?\G:\repo\Demo.uvprojx")),
                PathBuf::from(r"G:\repo\Demo.uvprojx")
            );
            assert_eq!(
                clean_canonical_path(PathBuf::from(r"\\?\UNC\server\share\Demo.uvprojx")),
                PathBuf::from(r"\\server\share\Demo.uvprojx")
            );
        }
    }
}
