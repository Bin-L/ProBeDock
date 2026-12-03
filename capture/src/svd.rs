use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use svd_parser::svd::{
    Access, BitRange, Cluster, DimElement, MaybeArray, Peripheral, Register, RegisterCluster,
};

#[derive(Clone, Debug, Serialize)]
pub struct SvdFieldInfo {
    pub name: String,
    pub bit_offset: u32,
    pub bit_width: u32,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SvdRegisterInfo {
    pub name: String,
    pub offset: u64,
    pub address: u64,
    pub size_bits: u32,
    pub access: String,
    pub reset_value: Option<u64>,
    pub description: Option<String>,
    pub fields: Vec<SvdFieldInfo>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SvdPeripheral {
    pub name: String,
    pub base_address: u64,
    pub group_name: Option<String>,
    pub description: Option<String>,
    pub registers: Vec<SvdRegisterInfo>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SvdPeripheralSummary {
    pub name: String,
    pub base_address: String,
    pub group_name: Option<String>,
    pub description: Option<String>,
    pub register_count: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct DecodedFieldValue {
    pub name: String,
    pub bits: String,
    pub value: u32,
    pub hex: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DecodedRegisterValue {
    pub name: String,
    pub address: String,
    pub offset: String,
    pub raw_value: String,
    pub fields: Vec<DecodedFieldValue>,
}

#[derive(Clone, Debug)]
pub struct SvdIndex {
    pub path: String,
    pub device_name: String,
    pub peripherals: BTreeMap<String, SvdPeripheral>,
}

fn bit_range_to_offset_width(br: &BitRange) -> (u32, u32) {
    (br.offset, br.width)
}

fn access_label(acc: Option<Access>) -> String {
    match acc {
        Some(Access::ReadOnly) => "RO".into(),
        Some(Access::WriteOnly) => "WO".into(),
        Some(Access::ReadWrite) => "RW".into(),
        Some(Access::WriteOnce) => "W1".into(),
        Some(Access::ReadWriteOnce) => "RW1".into(),
        None => "RW".into(),
    }
}

fn expand_dim_name(template: &str, idx: u32) -> String {
    if template.contains("%s") {
        template.replace("%s", &idx.to_string())
    } else {
        format!("{template}{idx}")
    }
}

fn dim_indices(dim: &DimElement) -> Vec<(String, u64)> {
    let mut out = Vec::with_capacity(dim.dim as usize);
    if let Some(ref index) = dim.dim_index {
        for (i, label) in index.iter().enumerate() {
            out.push((label.clone(), (i as u64) * u64::from(dim.dim_increment)));
        }
        if !out.is_empty() {
            return out;
        }
    }
    for i in 0..dim.dim {
        out.push((i.to_string(), u64::from(i) * u64::from(dim.dim_increment)));
    }
    out
}

fn expand_reg(reg: &Register, base_addr: u64, prefix: &str, prefix_off: u64) -> Vec<SvdRegisterInfo> {
    let mut out = Vec::new();
    match reg {
        MaybeArray::Single(info) => {
            let offset = prefix_off + info.address_offset as u64;
            let fields = info
                .fields
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter_map(|f| match f {
                    MaybeArray::Single(fi) => {
                        let (bit_offset, bit_width) = bit_range_to_offset_width(&fi.bit_range);
                        Some(SvdFieldInfo {
                            name: fi.name.clone(),
                            bit_offset,
                            bit_width,
                            description: fi.description.clone(),
                        })
                    }
                    MaybeArray::Array(fi, dim) => {
                        let (bit_offset, bit_width) = bit_range_to_offset_width(&fi.bit_range);
                        Some(SvdFieldInfo {
                            name: format!("{}[0..{}]", fi.name, dim.dim.saturating_sub(1)),
                            bit_offset,
                            bit_width,
                            description: fi.description.clone(),
                        })
                    }
                })
                .collect();
            out.push(SvdRegisterInfo {
                name: format!("{prefix}{}", info.name),
                offset,
                address: base_addr + offset,
                size_bits: info.properties.size.unwrap_or(32),
                access: access_label(info.properties.access),
                reset_value: info.properties.reset_value,
                description: info.description.clone(),
                fields,
            });
        }
        MaybeArray::Array(info, dim) => {
            let fields: Vec<SvdFieldInfo> = info
                .fields
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .filter_map(|f| match f {
                    MaybeArray::Single(fi) => {
                        let (bit_offset, bit_width) = bit_range_to_offset_width(&fi.bit_range);
                        Some(SvdFieldInfo {
                            name: fi.name.clone(),
                            bit_offset,
                            bit_width,
                            description: fi.description.clone(),
                        })
                    }
                    MaybeArray::Array(fi, d) => {
                        let (bit_offset, bit_width) = bit_range_to_offset_width(&fi.bit_range);
                        Some(SvdFieldInfo {
                            name: format!("{}[0..{}]", fi.name, d.dim.saturating_sub(1)),
                            bit_offset,
                            bit_width,
                            description: fi.description.clone(),
                        })
                    }
                })
                .collect();
            for (i, (label, stride)) in dim_indices(dim).into_iter().enumerate() {
                let name = if info.name.contains("%s") {
                    info.name.replace("%s", &label)
                } else {
                    expand_dim_name(&info.name, i as u32)
                };
                let offset = prefix_off + (info.address_offset as u64) + stride;
                out.push(SvdRegisterInfo {
                    name: format!("{prefix}{name}"),
                    offset,
                    address: base_addr + offset,
                    size_bits: info.properties.size.unwrap_or(32),
                    access: access_label(info.properties.access),
                    reset_value: info.properties.reset_value,
                    description: info.description.clone(),
                    fields: fields.clone(),
                });
            }
        }
    }
    out
}

fn collect_cluster_regs(
    items: &[RegisterCluster],
    base_addr: u64,
    prefix: &str,
    prefix_off: u64,
    out: &mut Vec<SvdRegisterInfo>,
) {
    for item in items {
        match item {
            RegisterCluster::Register(reg) => {
                out.extend(expand_reg(reg, base_addr, prefix, prefix_off));
            }
            RegisterCluster::Cluster(cluster) => match cluster {
                Cluster::Single(ci) => {
                    let sub_prefix = format!("{prefix}{}.", ci.name);
                    collect_cluster_regs(
                        &ci.children,
                        base_addr,
                        &sub_prefix,
                        prefix_off + ci.address_offset as u64,
                        out,
                    );
                }
                Cluster::Array(ci, dim) => {
                    for (idx, (label, stride)) in dim_indices(dim).into_iter().enumerate() {
                        let cname = if ci.name.contains("%s") {
                            ci.name.replace("%s", &label)
                        } else {
                            expand_dim_name(&ci.name, idx as u32)
                        };
                        let sub_prefix = format!("{prefix}{cname}.");
                        collect_cluster_regs(
                            &ci.children,
                            base_addr,
                            &sub_prefix,
                            prefix_off + (ci.address_offset as u64) + stride,
                            out,
                        );
                    }
                }
            },
        }
    }
}

impl SvdIndex {
    pub fn load(path: &Path) -> Result<Self, String> {
        let xml = fs::read_to_string(path)
            .map_err(|e| format!("读取 SVD 文件失败 ({}): {e}", path.display()))?;
        Self::parse_xml(path.display().to_string(), &xml)
    }

    pub fn parse_xml(path_label: String, xml: &str) -> Result<Self, String> {
        let device = svd_parser::parse(xml).map_err(|e| format!("解析 CMSIS-SVD 失败: {e}"))?;

        let mut raw_periphs = BTreeMap::new();
        for p in &device.peripherals {
            let info = match p {
                Peripheral::Single(pi) => pi,
                Peripheral::Array(pi, _) => pi,
            };
            raw_periphs.insert(info.name.clone(), info.clone());
        }

        let mut peripherals = BTreeMap::new();
        for p in &device.peripherals {
            let instances: Vec<(String, u64, &svd_parser::svd::PeripheralInfo)> = match p {
                Peripheral::Single(pi) => vec![(pi.name.clone(), pi.base_address, pi)],
                Peripheral::Array(pi, dim) => dim_indices(dim)
                    .into_iter()
                    .enumerate()
                    .map(|(i, (label, stride))| {
                        let name = if pi.name.contains("%s") {
                            pi.name.replace("%s", &label)
                        } else {
                            expand_dim_name(&pi.name, i as u32)
                        };
                        (name, pi.base_address + stride, pi)
                    })
                    .collect(),
            };

            for (inst_name, base_address, info) in instances {
                // Follow single or chained derivedFrom for register templates.
                let mut reg_source = info;
                let mut hops = 0;
                while reg_source.registers.is_none() {
                    let Some(ref parent_name) = reg_source.derived_from else {
                        break;
                    };
                    let Some(parent) = raw_periphs.get(parent_name) else {
                        break;
                    };
                    reg_source = parent;
                    hops += 1;
                    if hops > 8 {
                        break;
                    }
                }

                let mut regs = Vec::new();
                if let Some(ref children) = reg_source.registers {
                    collect_cluster_regs(children, base_address, "", 0, &mut regs);
                }
                regs.sort_by_key(|r| (r.offset, r.name.clone()));

                peripherals.insert(
                    inst_name.to_ascii_uppercase(),
                    SvdPeripheral {
                        name: inst_name,
                        base_address,
                        group_name: info
                            .group_name
                            .clone()
                            .or_else(|| reg_source.group_name.clone()),
                        description: info
                            .description
                            .clone()
                            .or_else(|| reg_source.description.clone()),
                        registers: regs,
                    },
                );
            }
        }

        Ok(Self {
            path: path_label,
            device_name: device.name,
            peripherals,
        })
    }

    pub fn list_peripherals(&self, filter: Option<&str>) -> Vec<SvdPeripheralSummary> {
        let needle = filter.map(|s| s.trim().to_ascii_lowercase()).unwrap_or_default();
        self.peripherals
            .values()
            .filter(|p| {
                needle.is_empty()
                    || p.name.to_ascii_lowercase().contains(&needle)
                    || p.group_name
                        .as_deref()
                        .is_some_and(|g| g.to_ascii_lowercase().contains(&needle))
            })
            .map(|p| SvdPeripheralSummary {
                name: p.name.clone(),
                base_address: format!("0x{:08X}", p.base_address),
                group_name: p.group_name.clone(),
                description: p.description.clone(),
                register_count: p.registers.len(),
            })
            .collect()
    }

    pub fn get_peripheral(&self, name: &str) -> Result<&SvdPeripheral, String> {
        let key = name.trim().to_ascii_uppercase();
        self.peripherals
            .get(&key)
            .ok_or_else(|| format!("SVD `{}` 中未找到外设 `{}`", self.device_name, name.trim()))
    }
}

pub fn decode_register_value(reg: &SvdRegisterInfo, raw: u32) -> DecodedRegisterValue {
    let mut fields = Vec::with_capacity(reg.fields.len());
    for f in &reg.fields {
        let width = f.bit_width.clamp(1, 32);
        let mask: u32 = if width == 32 {
            u32::MAX
        } else {
            (1u32 << width) - 1
        };
        let val = (raw >> f.bit_offset) & mask;
        let bits = if width == 1 {
            format!("[{}]", f.bit_offset)
        } else {
            format!("[{}:{}]", f.bit_offset + width - 1, f.bit_offset)
        };
        fields.push(DecodedFieldValue {
            name: f.name.clone(),
            bits,
            value: val,
            hex: format!("0x{val:X}"),
            description: f.description.clone(),
        });
    }
    DecodedRegisterValue {
        name: reg.name.clone(),
        address: format!("0x{:08X}", reg.address),
        offset: format!("0x{:02X}", reg.offset),
        raw_value: format!("0x{raw:08X}"),
        fields,
    }
}

fn normalize_device_token(dev: &str) -> String {
    dev.trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn svd_match_score(file_stem: &str, norm_device: &str) -> usize {
    let stem = normalize_device_token(file_stem);
    if stem.is_empty() || norm_device.is_empty() {
        return 0;
    }
    if stem == norm_device {
        return stem.len() + 100;
    }
    if norm_device.starts_with(&stem) {
        return stem.len() + 50;
    }
    if stem.starts_with(norm_device) {
        return norm_device.len() + 25;
    }
    // Check common wildcards like STM32F40x vs STM32F407
    let mut prefix = 0usize;
    for (a, b) in stem.bytes().zip(norm_device.bytes()) {
        if a == b || a == b'X' {
            prefix += 1;
        } else {
            break;
        }
    }
    if prefix >= 7 {
        prefix
    } else {
        0
    }
}

fn collect_svd_candidates(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth == 0 || !root.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_svd_candidates(&path, depth - 1, out);
        } else if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("svd"))
        {
            out.push(path);
        }
    }
}

pub fn discover_svd_file(
    custom_svd: Option<&str>,
    svd_hint: Option<&str>,
    uv4_path: Option<&str>,
    jlink_dir: Option<&str>,
    device: Option<&str>,
) -> Option<PathBuf> {
    if let Some(raw) = custom_svd.map(str::trim).filter(|s| !s.is_empty()) {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Some(p);
        }
    }

    let mut search_roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            search_roots.push(dir.join("svd"));
        }
    }
    if let Some(uv4) = uv4_path.map(Path::new) {
        if let Some(arm_dir) = uv4.parent().and_then(|p| p.parent()).map(|p| p.join("ARM")) {
            search_roots.push(arm_dir.join("SVD"));
            search_roots.push(arm_dir.join("SFD"));
        }
    }
    for base in [
        Path::new(r"C:\ST"),
        Path::new(r"D:\ST"),
        Path::new(r"D:\software"),
        Path::new(r"C:\Program Files\STMicroelectronics"),
    ] {
        if let Ok(entries) = fs::read_dir(base) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    let cube_svd = p.join("STMicroelectronics_CMSIS_SVD");
                    if cube_svd.is_dir() {
                        search_roots.push(cube_svd);
                    } else if p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .is_some_and(|n| n.to_ascii_uppercase().contains("SVD"))
                    {
                        search_roots.push(p);
                    }
                }
            }
        }
    }
    if let Some(jl) = jlink_dir.map(Path::new) {
        search_roots.push(jl.join("Devices"));
    }

    let mut svd_files = Vec::new();
    for root in search_roots {
        collect_svd_candidates(&root, 3, &mut svd_files);
    }

    // 1. Check Keil SFDFile hint filename (e.g. "$$Device:STM32F407ZGTx$CMSIS\SVD\STM32F40x.svd")
    if let Some(hint) = svd_hint.map(str::trim).filter(|s| !s.is_empty()) {
        let hp = Path::new(hint);
        if hp.is_file()
            && hp
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("svd"))
        {
            return Some(hp.to_path_buf());
        }
        let hint_file = hint.rsplit(['\\', '/', '$']).next().unwrap_or("");
        if let Some(found) = svd_files.iter().find(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(hint_file))
        }) {
            return Some(found.clone());
        }
    }

    // 2. Rank by normalized MCU device name prefix.
    let norm_dev = normalize_device_token(device.unwrap_or(""));
    if !norm_dev.is_empty() {
        let mut best: Option<(usize, PathBuf)> = None;
        for p in svd_files {
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let score = svd_match_score(stem, &norm_dev);
            if score > 0 && best.as_ref().is_none_or(|(bs, _)| score > *bs) {
                best = Some((score, p));
            }
        }
        if let Some((_, p)) = best {
            return Some(p);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SVD: &str = r#"<?xml version="1.0" encoding="utf-8"?>
<device schemaVersion="1.1">
  <name>STM32TEST</name>
  <peripherals>
    <peripheral>
      <name>USART1</name>
      <groupName>USART</groupName>
      <baseAddress>0x40011000</baseAddress>
      <registers>
        <register>
          <name>SR</name>
          <addressOffset>0x00</addressOffset>
          <size>32</size>
          <access>read-only</access>
          <fields>
            <field><name>TXE</name><bitOffset>7</bitOffset><bitWidth>1</bitWidth></field>
            <field><name>TC</name><bitOffset>6</bitOffset><bitWidth>1</bitWidth></field>
            <field><name>RXNE</name><bitOffset>5</bitOffset><bitWidth>1</bitWidth></field>
          </fields>
        </register>
        <register>
          <name>BRR</name>
          <addressOffset>0x08</addressOffset>
          <fields>
            <field><name>DIV_Mantissa</name><bitOffset>4</bitOffset><bitWidth>12</bitWidth></field>
            <field><name>DIV_Fraction</name><bitOffset>0</bitOffset><bitWidth>4</bitWidth></field>
          </fields>
        </register>
      </registers>
    </peripheral>
    <peripheral derivedFrom="USART1">
      <name>USART2</name>
      <baseAddress>0x40004400</baseAddress>
    </peripheral>
  </peripherals>
</device>"#;

    #[test]
    fn parses_svd_derived_peripherals_and_decodes_fields() {
        let idx = SvdIndex::parse_xml("mem.svd".into(), SAMPLE_SVD).unwrap();
        assert_eq!(idx.device_name, "STM32TEST");
        let u2 = idx.get_peripheral("usart2").unwrap();
        assert_eq!(u2.base_address, 0x4000_4400);
        let brr = u2.registers.iter().find(|r| r.name == "BRR").unwrap();
        assert_eq!(brr.address, 0x4000_4408);

        let decoded = decode_register_value(brr, 0x01A5);
        assert_eq!(decoded.raw_value, "0x000001A5");
        assert_eq!(decoded.fields[0].name, "DIV_Mantissa");
        assert_eq!(decoded.fields[0].value, 0x1A);
        assert_eq!(decoded.fields[1].name, "DIV_Fraction");
        assert_eq!(decoded.fields[1].value, 5);
    }

    #[test]
    fn scores_device_svd_filenames() {
        assert!(
            svd_match_score("STM32F407", "STM32F407ZGT6")
                > svd_match_score("STM32F405", "STM32F407ZGT6")
        );
        assert_eq!(svd_match_score("STM32G0B1", "STM32F407ZGT6"), 0);
    }

    #[test]
    fn optional_local_stm32f407_svd_smoke_check() {
        let p = Path::new(
            r"D:\software\STM32CubeCLT_1.16.0\STMicroelectronics_CMSIS_SVD\STM32F407.svd",
        );
        if p.is_file() {
            let idx = SvdIndex::load(p).unwrap();
            let list = idx.list_peripherals(Some("RCC"));
            assert!(!list.is_empty());
            let rcc = idx.get_peripheral("RCC").unwrap();
            assert!(rcc.registers.iter().any(|r| r.name == "CSR"));
        }
    }
}
