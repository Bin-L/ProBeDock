//! 固件镜像解析：把 .hex / .bin / .elf / .axf 展开成「物理地址 + 字节」分段，
//! 用于统计真实写入字节数，以及在跳过重复烧录前回读校验芯片里的实际内容。

use object::read::elf::{FileHeader, ProgramHeader};
use object::{elf, Endianness};
use std::fs;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub addr: u32,
    pub data: Vec<u8>,
}

const VERIFY_CHUNK: usize = 16 * 1024;

pub fn load_segments(path: &Path, bin_base: u32) -> Result<Vec<Segment>, String> {
    let bytes = fs::read(path).map_err(|e| format!("读取固件失败 ({}): {e}", path.display()))?;
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let segments = match ext.as_str() {
        "hex" | "ihex" => parse_ihex(&String::from_utf8_lossy(&bytes))?,
        "bin" => vec![Segment {
            addr: bin_base,
            data: bytes,
        }],
        _ => parse_elf_load_segments(&bytes)?,
    };
    if segments.iter().all(|s| s.data.is_empty()) {
        return Err(format!("固件不包含任何可烧录数据：{}", path.display()));
    }
    Ok(segments)
}

pub fn total_bytes(segments: &[Segment]) -> usize {
    segments.iter().map(|s| s.data.len()).sum()
}

/// 逐块回读并比较。任何读取失败或内容不同都视为「不一致」，由调用方重新烧录。
pub fn matches_target(
    segments: &[Segment],
    mut read: impl FnMut(u32, usize) -> Result<Vec<u8>, String>,
) -> bool {
    if total_bytes(segments) == 0 {
        return false;
    }
    segments.iter().all(|seg| {
        seg.data.chunks(VERIFY_CHUNK).enumerate().all(|(i, want)| {
            seg.addr
                .checked_add((i * VERIFY_CHUNK) as u32)
                .and_then(|addr| read(addr, want.len()).ok())
                .is_some_and(|got| got == want)
        })
    })
}

fn parse_ihex(text: &str) -> Result<Vec<Segment>, String> {
    let mut out: Vec<Segment> = Vec::new();
    let mut upper = 0u32;
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let bad = |why: &str| format!("Intel HEX 第 {} 行{why}", idx + 1);
        let body = line.strip_prefix(':').ok_or_else(|| bad("缺少起始冒号"))?;
        if !body.is_ascii() || body.len() % 2 != 0 || body.len() < 10 {
            return Err(bad("长度无效"));
        }
        let bytes = (0..body.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&body[i..i + 2], 16))
            .collect::<Result<Vec<u8>, _>>()
            .map_err(|_| bad("含有非十六进制字符"))?;
        if bytes.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) != 0 {
            return Err(bad("校验和错误"));
        }
        let len = bytes[0] as usize;
        if bytes.len() != len + 5 {
            return Err(bad("数据长度与声明不符"));
        }
        let offset = u32::from(u16::from_be_bytes([bytes[1], bytes[2]]));
        let data = &bytes[4..4 + len];
        match bytes[3] {
            0x00 => {
                let addr = upper.wrapping_add(offset);
                match out.last_mut() {
                    Some(last) if last.addr.wrapping_add(last.data.len() as u32) == addr => {
                        last.data.extend_from_slice(data);
                    }
                    _ => out.push(Segment {
                        addr,
                        data: data.to_vec(),
                    }),
                }
            }
            0x01 => break,
            0x02 | 0x04 if len == 2 => {
                let val = u32::from(u16::from_be_bytes([data[0], data[1]]));
                upper = if bytes[3] == 0x02 { val << 4 } else { val << 16 };
            }
            _ => {}
        }
    }
    Ok(out)
}

fn parse_elf_load_segments(bytes: &[u8]) -> Result<Vec<Segment>, String> {
    let err = |e: object::Error| format!("解析 ELF/AXF 程序段失败: {e}");
    let header = elf::FileHeader32::<Endianness>::parse(bytes).map_err(err)?;
    let endian = header.endian().map_err(err)?;
    let mut out = Vec::new();
    for ph in header.program_headers(endian, bytes).map_err(err)? {
        if ph.p_type(endian) != elf::PT_LOAD || ph.p_filesz(endian) == 0 {
            continue;
        }
        let data = ph
            .data(endian, bytes)
            .map_err(|_| "ELF/AXF 程序段越界".to_owned())?;
        out.push(Segment {
            addr: ph.p_paddr(endian),
            data: data.to_vec(),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_with_extended_address_and_rejects_bad_checksum() {
        let hex = ":020000040800F2\n:0400000001020304F2\n:0400040005060708DE\n:00000001FF\n";
        assert_eq!(
            parse_ihex(hex).unwrap(),
            vec![Segment {
                addr: 0x0800_0000,
                data: vec![1, 2, 3, 4, 5, 6, 7, 8]
            }]
        );
        assert!(parse_ihex(":0400000001020304F3\n").unwrap_err().contains("校验和"));
    }

    #[test]
    fn readback_detects_changed_or_unreadable_flash() {
        let segs = vec![Segment {
            addr: 0x0800_0000,
            data: (0..40_000u32).map(|i| i as u8).collect(),
        }];
        let flash = segs[0].data.clone();
        let read = |mem: &[u8], a: u32, n: usize| {
            let off = (a - 0x0800_0000) as usize;
            Ok(mem[off..off + n].to_vec())
        };
        assert!(matches_target(&segs, |a, n| read(&flash, a, n)));
        let mut half_written = flash.clone();
        half_written[39_999] ^= 0xFF;
        assert!(!matches_target(&segs, |a, n| read(&half_written, a, n)));
        assert!(!matches_target(&segs, |_, _| Err("SWD 断开".into())));
        assert!(!matches_target(&[], |_, _| Ok(Vec::new())));
    }

    #[test]
    fn elf_segments_use_physical_load_address() {
        let segs = load_segments(Path::new("tests/fixtures/cortex_m4.elf"), 0).unwrap();
        // .data 运行在 0x2000_0000，但烧录位置必须是 Flash 里的 LMA。
        assert!(segs.iter().all(|s| (0x0800_0000..0x0810_0000).contains(&s.addr)));
        assert!(total_bytes(&segs) > 16 * 1024);
    }
}
