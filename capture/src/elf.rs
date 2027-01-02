use addr2line::Loader;
use object::{elf, Object, ObjectSection, ObjectSymbol, SectionFlags, SectionKind, SymbolKind};
use regex::Regex;
use serde::Serialize;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

#[derive(Clone, Debug, Serialize)]
pub struct ElfSymbolInfo {
    pub name: String,
    pub demangled: String,
    pub address: String,
    pub addr_u32: u32,
    pub size: u64,
    pub kind: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct MemoryFootprint {
    pub flash_used_bytes: u64,
    pub ram_used_bytes: u64,
    pub ro_code_bytes: u64,
    pub ro_data_bytes: u64,
    pub rw_data_bytes: u64,
    pub zi_data_bytes: u64,
    pub flash_limit_bytes: Option<u64>,
    pub ram_limit_bytes: Option<u64>,
    pub flash_delta_bytes: Option<i64>,
    pub ram_delta_bytes: Option<i64>,
    pub source: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ElfSectionInfo {
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub kind: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ElfSummary {
    pub path: String,
    pub architecture: String,
    pub entry_point: u64,
    pub rtt_address: Option<u32>,
    pub main_address: Option<u32>,
    pub has_debug_info: bool,
    pub sections: Vec<ElfSectionInfo>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ResolvedLocation {
    pub address: String,
    pub function: Option<String>,
    pub file: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
}

pub fn inspect_elf(path: &Path) -> Result<ElfSummary, String> {
    let bytes = fs::read(path).map_err(|e| format!("读取 ELF/AXF 失败 ({}): {e}", path.display()))?;
    let obj = object::File::parse(&*bytes)
        .map_err(|e| format!("解析 ELF/AXF 失败 ({}): {e}", path.display()))?;

    let mut rtt_address = None;
    let mut main_address = None;
    for sym in obj.symbols() {
        if let Ok(name) = sym.name() {
            if name == "_SEGGER_RTT" && sym.address() != 0 {
                rtt_address = u32::try_from(sym.address()).ok();
            } else if name == "main" && sym.address() != 0 {
                main_address = u32::try_from(sym.address()).ok();
            }
        }
    }

    let mut has_debug_info = false;
    let mut sections = Vec::new();
    for sec in obj.sections() {
        let name = sec.name().unwrap_or("").to_owned();
        if name.starts_with(".debug_") {
            has_debug_info = true;
        }
        if sec.size() == 0 {
            continue;
        }
        let kind = match sec.kind() {
            SectionKind::Text => "text",
            SectionKind::UninitializedData => "bss",
            SectionKind::Debug | SectionKind::DebugString => "debug",
            SectionKind::Data => "data",
            SectionKind::ReadOnlyData | SectionKind::ReadOnlyString => "rodata",
            // .ARM.exidx / .init_array 等特殊段：按「占用内存 + 是否可写」归类。
            _ => match sec.flags() {
                SectionFlags::Elf { sh_flags } if sh_flags & u64::from(elf::SHF_ALLOC) != 0 => {
                    if sh_flags & u64::from(elf::SHF_WRITE) != 0 {
                        "data"
                    } else {
                        "rodata"
                    }
                }
                _ => "other",
            },
        };
        if kind != "debug" && sec.address() != 0 {
            sections.push(ElfSectionInfo {
                name,
                address: sec.address(),
                size: sec.size(),
                kind: kind.into(),
            });
        }
    }

    Ok(ElfSummary {
        path: path.display().to_string(),
        architecture: format!("{:?}", obj.architecture()),
        entry_point: obj.entry(),
        rtt_address,
        main_address,
        has_debug_info,
        sections,
    })
}

pub fn extract_rtt_addr_from_map(map_path: &Path) -> Option<u32> {
    let content = fs::read_to_string(map_path).ok()?;
    // Keil ARMCC/ARMCLANG map format:
    //   _SEGGER_RTT                              0x20000400   Data         168  segger_rtt.o(.bss._SEGGER_RTT)
    let keil_re = Regex::new(r"(?m)\b_SEGGER_RTT\s+0x([0-9a-fA-F]+)\b").ok()?;
    if let Some(cap) = keil_re.captures(&content) {
        if let Ok(addr) = u32::from_str_radix(&cap[1], 16) {
            return Some(addr);
        }
    }
    // GNU ld map format:
    //   0x20000400                _SEGGER_RTT
    let gnu_re = Regex::new(r"(?m)\b0x([0-9a-fA-F]+)\s+_SEGGER_RTT\b").ok()?;
    if let Some(cap) = gnu_re.captures(&content) {
        if let Ok(addr) = u32::from_str_radix(&cap[1], 16) {
            return Some(addr);
        }
    }
    None
}

pub fn resolve_rtt_address(elf_path: Option<&Path>, map_path: Option<&Path>) -> Option<u32> {
    if let Some(elf) = elf_path {
        if elf.is_file() {
            if let Ok(summary) = inspect_elf(elf) {
                if summary.rtt_address.is_some() {
                    return summary.rtt_address;
                }
            }
        }
    }
    if let Some(map) = map_path {
        if map.is_file() {
            if let Some(addr) = extract_rtt_addr_from_map(map) {
                return Some(addr);
            }
        }
    }
    None
}

pub struct ElfSymbolizer {
    loader: Loader,
    bytes: Vec<u8>,
    /// Arm 代码地址的最低位是 Thumb 标志，查找前要抹掉；Xtensa 指令可以从奇数地址开始。
    thumb: bool,
}

impl ElfSymbolizer {
    pub fn load(path: &Path) -> Result<Self, String> {
        let loader =
            Loader::new(path).map_err(|e| format!("加载 DWARF 调试符号失败 ({}): {e}", path.display()))?;
        let bytes = fs::read(path)
            .map_err(|e| format!("读取符号文件失败 ({}): {e}", path.display()))?;
        let thumb = object::File::parse(&*bytes).map_or(true, |o| o.architecture() == object::Architecture::Arm);
        Ok(Self { loader, bytes, thumb })
    }

    fn code_addr(&self, addr: u32) -> u32 {
        if self.thumb { addr & !1 } else { addr }
    }

    fn clean_dwarf_file(raw: Option<&str>) -> Option<String> {
        raw.map(|s| {
            #[cfg(windows)]
            if let Some(stripped) = s.strip_prefix(r"\\?\") {
                return stripped.to_owned();
            }
            s.to_owned()
        })
    }

    fn is_in_allocated_section(&self, addr: u64) -> bool {
        if addr == 0 {
            return false;
        }
        let Ok(obj) = object::File::parse(&*self.bytes) else {
            return false;
        };
        let mut has_any = false;
        for sec in obj.sections() {
            let start = sec.address();
            let size = sec.size();
            if start == 0 || size == 0 {
                continue;
            }
            if matches!(
                sec.kind(),
                SectionKind::Text
                    | SectionKind::Data
                    | SectionKind::ReadOnlyData
                    | SectionKind::ReadOnlyString
                    | SectionKind::UninitializedData
            ) {
                has_any = true;
                if addr >= start && addr < start.saturating_add(size) {
                    return true;
                }
            }
        }
        !has_any
    }

    pub fn resolve(&self, addr: u32, is_return_addr: bool) -> ResolvedLocation {
        let clean = self.code_addr(addr);
        let candidates: [u64; 2] = if is_return_addr {
            [u64::from(clean.saturating_sub(2)), u64::from(clean)]
        } else {
            [u64::from(clean), u64::from(clean.saturating_sub(2))]
        };

        for probe in candidates {
            if probe == 0 {
                continue;
            }
            if let Ok(mut frames) = self.loader.find_frames(probe) {
                if let Ok(Some(frame)) = frames.next() {
                    let func = frame
                        .function
                        .as_ref()
                        .and_then(|f| f.demangle().ok())
                        .map(|s| s.into_owned());
                    let loc = frame.location;
                    if func.is_some() || loc.is_some() {
                        return ResolvedLocation {
                            address: format!("0x{addr:08X}"),
                            function: func.or_else(|| self.find_symbol_name(probe)),
                            file: Self::clean_dwarf_file(loc.as_ref().and_then(|l| l.file)),
                            line: loc.as_ref().and_then(|l| l.line),
                            column: loc.as_ref().and_then(|l| l.column),
                        };
                    }
                }
            }
            if let Ok(Some(loc)) = self.loader.find_location(probe) {
                return ResolvedLocation {
                    address: format!("0x{addr:08X}"),
                    function: self.find_symbol_name(probe),
                    file: Self::clean_dwarf_file(loc.file),
                    line: loc.line,
                    column: loc.column,
                };
            }
        }

        ResolvedLocation {
            address: format!("0x{addr:08X}"),
            function: self.find_symbol_name(u64::from(clean)),
            file: None,
            line: None,
            column: None,
        }
    }

    pub fn is_code_address(&self, addr: u32) -> bool {
        let clean = u64::from(self.code_addr(addr));
        if clean == 0 {
            return false;
        }
        if let Ok(obj) = object::File::parse(&*self.bytes) {
            let mut has_text_section = false;
            for sec in obj.sections() {
                if sec.kind() == SectionKind::Text && sec.size() > 0 {
                    has_text_section = true;
                    let start = sec.address();
                    let end = start.saturating_add(sec.size());
                    if clean >= start && clean < end {
                        return true;
                    }
                }
            }
            if !has_text_section {
                for sym in obj.symbols() {
                    let start = sym.address();
                    let size = sym.size();
                    if sym.kind() == object::SymbolKind::Text
                        && start > 0
                        && size > 0
                        && clean >= start
                        && clean < start.saturating_add(size)
                    {
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn resolve_inline_addresses(&self, text: &str) -> Vec<ResolvedLocation> {
        let Ok(hex_re) = Regex::new(r"\b0x([0-9a-fA-F]{6,8})\b") else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for cap in hex_re.captures_iter(text) {
            let Ok(val) = u32::from_str_radix(&cap[1], 16) else {
                continue;
            };
            if !seen.insert(val) || !self.is_code_address(val) {
                continue;
            }
            let loc = self.resolve(val, self.thumb && (val & 1) == 1);
            if loc.function.is_some() || loc.file.is_some() {
                out.push(loc);
            }
            // ESP32 的 Backtrace 一行就是整条调用链，只取前几个会丢掉真正的调用者。
            if out.len() >= 12 {
                break;
            }
        }
        out
    }

    fn find_symbol_name(&self, addr: u64) -> Option<String> {
        // Avoid matching arbitrary unmapped values (e.g. 0xDEADBEEF or random stack ints) to the last ELF symbol.
        if !self.is_in_allocated_section(addr) {
            return None;
        }
        if let Ok(obj) = object::File::parse(&*self.bytes) {
            let mut best: Option<(u64, String)> = None;
            for sym in obj.symbols() {
                let start = sym.address();
                if start == 0 || addr < start {
                    continue;
                }
                let size = sym.size();
                let in_range = if size > 0 {
                    addr < start.saturating_add(size)
                } else {
                    addr.saturating_sub(start) < 0x1000
                };
                if in_range {
                    if let Ok(name) = sym.name() {
                        if !name.starts_with('$') {
                            let replace = best.as_ref().is_none_or(|(b, _)| start > *b);
                            if replace {
                                best = Some((start, name.to_owned()));
                            }
                        }
                    }
                }
            }
            if let Some((start, name)) = best {
                let offset = addr - start;
                if offset == 0 {
                    return Some(name);
                }
                return Some(format!("{name}+0x{offset:X}"));
            }
        }
        if let Some(name) = self.loader.find_symbol(addr) {
            return Some(addr2line::demangle_auto(name.into(), None).into_owned());
        }
        None
    }
}

fn visit_symbols(
    elf_path: &Path,
    mut visit: impl FnMut(ElfSymbolInfo) -> bool,
) -> Result<(), String> {
    let bytes =
        fs::read(elf_path).map_err(|e| format!("读取 ELF/AXF 失败 ({}): {e}", elf_path.display()))?;
    let obj = object::File::parse(&*bytes)
        .map_err(|e| format!("解析 ELF/AXF 失败 ({}): {e}", elf_path.display()))?;
    for sym in obj.symbols() {
        let Ok(name) = sym.name() else {
            continue;
        };
        if name.is_empty() || name.starts_with('$') || sym.address() == 0 {
            continue;
        }
        let kind = match sym.kind() {
            SymbolKind::Text => "func",
            SymbolKind::Data => "data",
            _ => continue,
        };
        let Ok(addr_u32) = u32::try_from(sym.address()) else {
            continue;
        };
        let info = ElfSymbolInfo {
            name: name.to_owned(),
            demangled: addr2line::demangle_auto(name.into(), None).into_owned(),
            address: format!("0x{addr_u32:08X}"),
            addr_u32,
            size: sym.size(),
            kind: kind.into(),
        };
        if !visit(info) {
            break;
        }
    }
    Ok(())
}

pub fn list_symbols(
    elf_path: &Path,
    filter: Option<&str>,
    kind_filter: Option<&str>,
    limit: usize,
) -> Result<Vec<ElfSymbolInfo>, String> {
    let needle = filter.map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
    let kind_req = kind_filter.map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
    let max_items = limit.clamp(1, 500);

    let mut out = Vec::new();
    visit_symbols(elf_path, |sym| {
        let kind_ok = kind_req.is_empty() || kind_req == "all" || sym.kind == kind_req;
        let name_ok = needle.is_empty()
            || sym.name.to_ascii_lowercase().contains(&needle)
            || sym.demangled.to_ascii_lowercase().contains(&needle);
        if kind_ok && name_ok {
            out.push(sym);
        }
        out.len() < max_items
    })?;
    Ok(out)
}

/// 只接受精确符号名。读写变量、打断点都依赖它，模糊命中会静默操作到别的变量，
/// 所以找不到或有重名时返回候选列表，由调用方改用准确名称或地址。
pub fn find_symbol(elf_path: &Path, symbol_name: &str) -> Result<ElfSymbolInfo, String> {
    let target = symbol_name.trim();
    if target.is_empty() {
        return Err("符号名不能为空".into());
    }
    let needle = target.to_ascii_lowercase();
    let mut exact: Vec<ElfSymbolInfo> = Vec::new();
    let mut similar: Vec<String> = Vec::new();
    visit_symbols(elf_path, |sym| {
        if sym.name == target || sym.demangled == target {
            if !exact.iter().any(|e| e.addr_u32 == sym.addr_u32) {
                exact.push(sym);
            }
        } else if similar.len() < 8
            && (sym.name.to_ascii_lowercase().contains(&needle)
                || sym.demangled.to_ascii_lowercase().contains(&needle))
        {
            similar.push(sym.demangled);
        }
        true
    })?;
    match exact.len() {
        1 => Ok(exact.remove(0)),
        0 => {
            let hint = if similar.is_empty() {
                String::new()
            } else {
                format!("；名称相近的符号：{}", similar.join(", "))
            };
            Err(format!("未在 {} 中找到符号 `{target}`{hint}", elf_path.display()))
        }
        _ => {
            let list: Vec<String> = exact
                .iter()
                .map(|s| format!("{} ({}, {} 字节)", s.address, s.kind, s.size))
                .collect();
            Err(format!(
                "符号 `{target}` 存在多个同名定义（通常是不同文件中的 static），请改用地址访问：{}",
                list.join(", ")
            ))
        }
    }
}

pub fn parse_keil_map_footprint(map_path: &Path) -> Option<MemoryFootprint> {
    let content = fs::read_to_string(map_path).ok()?;
    let ro_re = Regex::new(r"Total RO\s+Size\s*\([^)]*\)\s+(\d+)").ok()?;
    let rw_re = Regex::new(r"Total RW\s+Size\s*\([^)]*\)\s+(\d+)").ok()?;
    let rom_re = Regex::new(r"Total ROM Size\s*\([^)]*\)\s+(\d+)").ok()?;
    let ro_total = ro_re
        .captures(&content)
        .and_then(|c| c[1].parse::<u64>().ok());
    let rw_total = rw_re
        .captures(&content)
        .and_then(|c| c[1].parse::<u64>().ok());
    let rom_total = rom_re
        .captures(&content)
        .and_then(|c| c[1].parse::<u64>().ok());

    let detail_re = Regex::new(
        r"(?m)^\s*(\d+)\s+\d+\s+(\d+)\s+(\d+)\s+(\d+)\s+\d+\s+Grand Totals\b",
    )
    .ok()?;
    let (ro_code, ro_data, rw_data, zi_data) = if let Some(cap) = detail_re.captures(&content) {
        (
            cap[1].parse::<u64>().unwrap_or(0),
            cap[2].parse::<u64>().unwrap_or(0),
            cap[3].parse::<u64>().unwrap_or(0),
            cap[4].parse::<u64>().unwrap_or(0),
        )
    } else {
        let ro = ro_total?;
        let rw = rw_total?;
        let rw_data = rom_total.map(|rom| rom.saturating_sub(ro)).unwrap_or(0);
        let zi_data = rw.saturating_sub(rw_data);
        (ro, 0, rw_data, zi_data)
    };

    let flash_used = rom_total.unwrap_or_else(|| ro_code + ro_data + rw_data);
    let ram_used = rw_total.unwrap_or_else(|| rw_data + zi_data);
    Some(MemoryFootprint {
        flash_used_bytes: flash_used,
        ram_used_bytes: ram_used,
        ro_code_bytes: ro_code,
        ro_data_bytes: ro_data,
        rw_data_bytes: rw_data,
        zi_data_bytes: zi_data,
        flash_limit_bytes: None,
        ram_limit_bytes: None,
        flash_delta_bytes: None,
        ram_delta_bytes: None,
        source: map_path.display().to_string(),
    })
}

pub fn compute_footprint(
    elf_path: Option<&Path>,
    map_path: Option<&Path>,
    flash_limit_bytes: Option<u64>,
    ram_limit_bytes: Option<u64>,
) -> Option<MemoryFootprint> {
    let mut fp = map_path
        .filter(|p| p.is_file())
        .and_then(parse_keil_map_footprint)
        .or_else(|| {
            let elf = elf_path.filter(|p| p.is_file())?;
            let summary = inspect_elf(elf).ok()?;
            let mut ro_code = 0u64;
            let mut ro_data = 0u64;
            let mut rw_data = 0u64;
            let mut zi_data = 0u64;
            for sec in &summary.sections {
                match sec.kind.as_str() {
                    "text" => ro_code += sec.size,
                    "rodata" => ro_data += sec.size,
                    "data" => rw_data += sec.size,
                    "bss" => zi_data += sec.size,
                    _ => {}
                }
            }
            Some(MemoryFootprint {
                flash_used_bytes: ro_code + ro_data + rw_data,
                ram_used_bytes: rw_data + zi_data,
                ro_code_bytes: ro_code,
                ro_data_bytes: ro_data,
                rw_data_bytes: rw_data,
                zi_data_bytes: zi_data,
                flash_limit_bytes: None,
                ram_limit_bytes: None,
                flash_delta_bytes: None,
                ram_delta_bytes: None,
                source: elf.display().to_string(),
            })
        })?;
    fp.flash_limit_bytes = flash_limit_bytes;
    fp.ram_limit_bytes = ram_limit_bytes;
    Some(fp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn parses_keil_and_gnu_map_rtt_symbol() {
        let dir = std::env::temp_dir().join("tracebench_elf_map_test");
        let _ = fs::create_dir_all(&dir);
        let keil_map = dir.join("keil.map");
        let mut f = fs::File::create(&keil_map).unwrap();
        writeln!(
            f,
            "    _SEGGER_RTT                              0x20000400   Data         168  segger_rtt.o(.bss._SEGGER_RTT)"
        )
        .unwrap();
        assert_eq!(extract_rtt_addr_from_map(&keil_map), Some(0x2000_0400));

        let gnu_map = dir.join("gnu.map");
        let mut f2 = fs::File::create(&gnu_map).unwrap();
        writeln!(f2, "                0x20000abc                _SEGGER_RTT").unwrap();
        assert_eq!(extract_rtt_addr_from_map(&gnu_map), Some(0x2000_0abc));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_keil_map_memory_footprint() {
        let dir = std::env::temp_dir().join("tracebench_map_footprint_test");
        let _ = fs::create_dir_all(&dir);
        let mp = dir.join("fw.map");
        let mut f = fs::File::create(&mp).unwrap();
        writeln!(
            f,
            "    24576       1024       2048        512       4096          0   Grand Totals\n\
             Total RO  Size (Code + RO Data)                26624 (  26.00kB)\n\
             Total RW  Size (RW Data + ZI Data)              4608 (   4.50kB)\n\
             Total ROM Size (Code + RO Data + RW Data)      27136 (  26.50kB)"
        )
        .unwrap();
        let fp = compute_footprint(None, Some(&mp), Some(1024 * 1024), Some(128 * 1024)).unwrap();
        assert_eq!(fp.flash_used_bytes, 27136);
        assert_eq!(fp.ram_used_bytes, 4608);
        assert_eq!(fp.ro_code_bytes, 24576);
        assert_eq!(fp.ro_data_bytes, 2048);
        assert_eq!(fp.rw_data_bytes, 512);
        assert_eq!(fp.zi_data_bytes, 4096);
        assert_eq!(fp.flash_limit_bytes, Some(1024 * 1024));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleans_windows_verbatim_dwarf_paths() {
        #[cfg(windows)]
        assert_eq!(
            ElfSymbolizer::clean_dwarf_file(Some(r"\\?\G:\repo\app.c")).as_deref(),
            Some(r"G:\repo\app.c")
        );
        assert_eq!(
            ElfSymbolizer::clean_dwarf_file(Some("/src/app.c")).as_deref(),
            Some("/src/app.c")
        );
    }

    const FIXTURE: &str = "tests/fixtures/cortex_m4.elf";

    #[test]
    fn find_symbol_requires_exact_name_and_lists_candidates() {
        let p = Path::new(FIXTURE);
        let err = find_symbol(p, "speed_limit").unwrap_err();
        assert!(err.contains("motor_speed_limit_max"), "{err}");
        let sym = find_symbol(p, "motor_speed_limit_max").unwrap();
        assert_eq!((sym.size, sym.kind.as_str()), (4, "data"));
        assert_eq!(find_symbol(p, "flag").unwrap().size, 1);
    }

    #[test]
    fn find_symbol_rejects_ambiguous_static_names() {
        let err = find_symbol(Path::new(FIXTURE), "dup_state").unwrap_err();
        assert!(err.contains("多个同名定义"), "{err}");
    }

    #[test]
    fn elf_footprint_keeps_rodata_out_of_ram() {
        let fp = compute_footprint(Some(Path::new(FIXTURE)), None, None, None).unwrap();
        assert!(fp.ro_data_bytes >= 16 * 1024);
        assert!(fp.ram_used_bytes < 2 * 1024, "ram={}", fp.ram_used_bytes);
        assert!(fp.flash_used_bytes > 16 * 1024);
    }
}
