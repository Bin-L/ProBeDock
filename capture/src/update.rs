//! 在线更新：读取更新清单、核对发布签名、下载安装包。只有桌面端使用。
//!
//! 清单与签名由发布服务生成：`manifest.json` 给出版本和安装包，`manifest.json.sig`
//! 是发布者对“软件名 + 版本 + 各文件哈希”的 Ed25519 签名。两者一致、签名有效才会下载，
//! 下载后再核对大小和 SHA-256，所以更新服务器或传输途中被篡改都不会装上。

use base64::prelude::{Engine, BASE64_STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const SERVER: &str = "https://update.orivo.top/probedock/";
const APP: &str = "probedock";
/// 清单里 Windows 安装包所在的字段，发布时为 `--file win=...`。
const SLOT: &str = "win";
/// 发布公钥（ed25519_dddfc0b665ee）。对应的私钥只在发布者手里；更换后旧版本无法再自动更新。
const PUBLIC_KEY: [u8; 32] = [
    0x1f, 0x45, 0xda, 0x39, 0x85, 0x09, 0x2e, 0xde, 0xa9, 0x23, 0xbe, 0x81, 0x78, 0x32, 0xfa, 0x6e,
    0xf1, 0xc9, 0x8f, 0x10, 0x5f, 0x49, 0x42, 0x0d, 0x57, 0x4f, 0x4a, 0xe2, 0xdc, 0x41, 0x20, 0x33,
];
const MAX_PACKAGE: u64 = 120 << 20;
/// 分段下载：每段单独限时和重试，网络卡住时能及时发现，不必整个重来。
const CHUNK: u64 = 1 << 20;
const CHUNK_TRIES: u32 = 4;

#[derive(Deserialize)]
struct Package {
    url: String,
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct Manifest {
    version: String,
    #[serde(default)]
    notes: String,
    #[serde(default, rename = "publishedAt")]
    published_at: String,
    win: Option<Package>,
}

/// 签名覆盖的文件信息。字段按字母排序，与发布工具的规范化 JSON 一致，不能调整顺序。
#[derive(Deserialize, Serialize)]
struct SignedFile {
    filename: String,
    sha256: String,
    size: u64,
    slot: String,
}

#[derive(Serialize)]
struct Payload<'a> {
    app: &'a str,
    files: &'a [SignedFile],
    version: &'a str,
}

#[derive(Deserialize)]
struct Sidecar {
    version: String,
    files: Vec<SignedFile>,
    #[serde(default)]
    signature: String,
}

/// 一个已通过签名校验的新版本。
#[derive(Clone, Debug, Serialize)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub published_at: String,
    pub size: u64,
    #[serde(skip)]
    filename: String,
    #[serde(skip)]
    sha256: String,
}

fn parse_version(v: &str) -> Option<(u32, u32, u32)> {
    let mut it = v.trim().split('.').map(|p| p.parse::<u32>().ok());
    let out = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(out)
}

/// `a` 是否比 `b` 新；任一个认不出来都算否。
pub fn is_newer(a: &str, b: &str) -> bool {
    matches!((parse_version(a), parse_version(b)), (Some(a), Some(b)) if a > b)
}

/// 文件名要拼进网址和本机路径，只接受最普通的写法。
fn safe_filename(name: &str) -> bool {
    name.len() <= 128
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.ends_with(".exe")
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn verify(manifest: &[u8], sidecar: &[u8], key: &[u8; 32]) -> Result<Release, String> {
    let m: Manifest = serde_json::from_slice(manifest).map_err(|e| format!("更新清单格式不对：{e}"))?;
    let mut s: Sidecar = serde_json::from_slice(sidecar).map_err(|e| format!("更新签名格式不对：{e}"))?;
    if m.version != s.version {
        return Err("更新服务器正在发布新版本，请过一会儿再试".into());
    }
    s.files.sort_by(|a, b| a.slot.cmp(&b.slot));
    let payload = serde_json::to_vec(&Payload { app: APP, files: &s.files, version: &s.version })
        .map_err(|e| e.to_string())?;
    let bad = || "更新的签名无效，可能被篡改，已停止更新".to_owned();
    let sig = BASE64_STANDARD.decode(s.signature.trim()).map_err(|_| bad())?;
    let sig = Signature::from_slice(&sig).map_err(|_| bad())?;
    VerifyingKey::from_bytes(key)
        .and_then(|k| k.verify_strict(&payload, &sig))
        .map_err(|_| bad())?;

    let pkg = m.win.ok_or("这个版本没有 Windows 安装包")?;
    let filename = pkg.url.strip_prefix("packages/").unwrap_or_default();
    // 清单本身没有签名，安装包信息必须与签名里的逐项相同。
    let signed = s.files.iter().any(|f| {
        f.slot == SLOT && f.filename == filename && f.size == pkg.size && f.sha256 == pkg.sha256
    });
    if !signed {
        return Err(bad());
    }
    if !safe_filename(filename) || pkg.size == 0 || pkg.size > MAX_PACKAGE {
        return Err("更新清单里的安装包信息不正常，已停止更新".into());
    }
    Ok(Release {
        version: m.version,
        notes: m.notes,
        published_at: m.published_at,
        size: pkg.size,
        filename: filename.to_owned(),
        sha256: pkg.sha256,
    })
}

struct Client {
    agent: ureq::Agent,
    base: String,
}

impl Client {
    fn new(base: &str) -> Self {
        let config = ureq::Agent::config_builder()
            .https_only(base.starts_with("https://"))
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(60)))
            .user_agent(format!("ProbeDock/{VERSION}"));
        #[cfg(windows)]
        let config = config.tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::NativeTls)
                .root_certs(ureq::tls::RootCerts::PlatformVerifier)
                .build(),
        );
        Self { agent: config.build().new_agent(), base: base.to_owned() }
    }

    /// 读取小文件；服务器上没有时返回 None。
    fn text(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
        let mut resp = self
            .agent
            .get(format!("{}{name}", self.base))
            .header("Cache-Control", "no-cache")
            .call()
            .map_err(|e| format!("连不上更新服务器：{e}"))?;
        match resp.status().as_u16() {
            200 => resp
                .body_mut()
                .with_config()
                .limit(256 << 10)
                .read_to_vec()
                .map(Some)
                .map_err(|e| format!("读取更新信息失败：{e}")),
            404 => Ok(None),
            s => Err(format!("更新服务器返回错误（HTTP {s}）")),
        }
    }

    fn latest(&self, key: &[u8; 32]) -> Result<Option<Release>, String> {
        let Some(manifest) = self.text("manifest.json")? else { return Ok(None) };
        let sidecar = self
            .text("manifest.json.sig")?
            .ok_or("更新服务器上没有签名文件，无法确认更新是否可信")?;
        verify(&manifest, &sidecar, key).map(Some)
    }

    fn chunk(&self, url: &str, from: u64, to: u64) -> Result<Vec<u8>, String> {
        let mut resp = self
            .agent
            .get(url)
            .header("Range", format!("bytes={from}-{to}"))
            .call()
            .map_err(|e| e.to_string())?;
        if resp.status().as_u16() != 206 {
            return Err(format!("HTTP {}", resp.status().as_u16()));
        }
        let want = to - from + 1;
        let mut buf = Vec::with_capacity(want as usize);
        resp.body_mut().as_reader().take(want + 1).read_to_end(&mut buf).map_err(|e| e.to_string())?;
        if buf.len() as u64 != want {
            return Err("收到的数据长度不对".into());
        }
        Ok(buf)
    }

    fn download(&self, r: &Release, dir: &Path, progress: &dyn Fn(u64)) -> Result<PathBuf, String> {
        let url = format!("{}packages/{}", self.base, r.filename);
        fs::create_dir_all(dir).map_err(|e| format!("无法创建下载目录：{e}"))?;
        let path = dir.join(&r.filename);
        let part = dir.join(format!("{}.part", r.filename));
        let write_err = |e: std::io::Error| format!("保存安装包失败：{e}");
        let mut file = fs::File::create(&part).map_err(write_err)?;
        let mut hash = Sha256::new();
        let mut done = 0;
        progress(done);
        while done < r.size {
            let end = (done + CHUNK).min(r.size) - 1;
            let mut tries = 1;
            let data = loop {
                match self.chunk(&url, done, end) {
                    Ok(d) => break d,
                    Err(e) if tries >= CHUNK_TRIES => {
                        return Err(format!("下载中断（已完成 {}%）：{e}", done * 100 / r.size));
                    }
                    Err(_) => std::thread::sleep(Duration::from_secs(u64::from(tries))),
                }
                tries += 1;
            };
            hash.update(&data);
            file.write_all(&data).map_err(write_err)?;
            done = end + 1;
            progress(done);
        }
        file.sync_all().map_err(write_err)?;
        drop(file);
        let actual: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
        if actual != r.sha256 {
            let _ = fs::remove_file(&part);
            return Err("下载的安装包校验不通过，请重试".into());
        }
        fs::rename(&part, &path).map_err(write_err)?;
        Ok(path)
    }
}

/// 比当前版本新的已签名版本；没有则为 None。
pub fn check() -> Result<Option<Release>, String> {
    let latest = Client::new(SERVER).latest(&PUBLIC_KEY)?;
    Ok(latest.filter(|r| is_newer(&r.version, VERSION)))
}

/// 下载并核对安装包，返回本机路径。`progress` 收到已下载的字节数。
pub fn download(r: &Release, dir: &Path, progress: &dyn Fn(u64)) -> Result<PathBuf, String> {
    Client::new(SERVER).download(r, dir, progress)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const FILE: &str = "ProbeDock_9.0.0_x64-setup.exe";

    fn sha(data: &[u8]) -> String {
        Sha256::digest(data).iter().map(|b| format!("{b:02x}")).collect()
    }

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[7; 32])
    }

    /// 按发布服务的格式生成清单和签名。
    fn publish(version: &str, filename: &str, data: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let (size, sha256) = (data.len(), sha(data));
        let payload = format!(
            r#"{{"app":"probedock","files":[{{"filename":"{filename}","sha256":"{sha256}","size":{size},"slot":"win"}}],"version":"{version}"}}"#
        );
        let sig = BASE64_STANDARD.encode(key().sign(payload.as_bytes()).to_bytes());
        let manifest = serde_json::json!({
            "channel": "stable", "version": version, "publishedAt": "2027-01-02T00:00:00Z", "notes": "说明",
            "win": {"url": format!("packages/{filename}"), "size": size, "sha256": sha256},
        });
        let sidecar = serde_json::json!({
            "app": "probedock", "version": version, "status": "signed", "alg": "Ed25519", "signature": sig,
            "files": [{"slot": "win", "filename": filename, "size": size, "sha256": sha256, "crc32": "0"}],
        });
        (manifest.to_string().into_bytes(), sidecar.to_string().into_bytes())
    }

    #[test]
    fn only_a_higher_version_counts_as_newer() {
        assert!(is_newer("0.0.10", "0.0.9") && is_newer("1.0.0", "0.9.9"));
        for (a, b) in [("0.0.3", "0.0.3"), ("0.0.2", "0.0.3"), ("", "0.0.3"), ("0.0.4-beta", "0.0.3"), ("1.2.3.4", "0.0.3")] {
            assert!(!is_newer(a, b), "{a} {b}");
        }
    }

    /// 签名由 sfpub_cli.py 生成，确认两边的规范化格式一致。
    #[test]
    fn accepts_a_signature_from_the_real_publish_tool() {
        let hash = "a".repeat(64);
        let manifest = format!(
            r#"{{"version":"9.0.0","win":{{"url":"packages/{FILE}","size":1234,"sha256":"{hash}"}}}}"#
        );
        let sidecar = format!(
            r#"{{"version":"9.0.0","files":[{{"slot":"win","filename":"{FILE}","size":1234,"sha256":"{hash}"}}],"signature":"pmRFeyvzwpQTIMLk8mpVavgLG32T/32hNcICfs0Cs9ffrOUgGEwJlewGn5ybbmJjDqMdHp9OdH2YV0qpUOwkBg=="}}"#
        );
        assert_eq!(verify(manifest.as_bytes(), sidecar.as_bytes(), &PUBLIC_KEY).unwrap().version, "9.0.0");
    }

    #[test]
    fn rejects_anything_the_publisher_did_not_sign() {
        let k = key().verifying_key().to_bytes();
        let (m, s) = publish("9.0.0", FILE, b"MZ data");
        assert_eq!(verify(&m, &s, &k).unwrap().filename, FILE);
        // 别人的密钥。
        assert!(verify(&m, &s, &PUBLIC_KEY).unwrap_err().contains("签名无效"));
        // 清单换成别的安装包，签名文件不变。
        let (other, _) = publish("9.0.0", FILE, b"MZ evil");
        assert!(verify(&other, &s, &k).unwrap_err().contains("签名无效"));
        // 连签名文件里的哈希一起改。
        let forged = String::from_utf8(s.clone()).unwrap().replace(&sha(b"MZ data"), &sha(b"MZ evil"));
        assert!(verify(&other, forged.as_bytes(), &k).unwrap_err().contains("签名无效"));
        // 拿旧版本的签名冒充新版本。
        let bump = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap().replace("\"version\":\"9.0.0\"", "\"version\":\"9.0.1\"");
        assert!(verify(bump(&m).as_bytes(), &s, &k).unwrap_err().contains("正在发布"));
        assert!(verify(bump(&m).as_bytes(), bump(&s).as_bytes(), &k).unwrap_err().contains("签名无效"));
        // 没有签名。
        let unsigned = br#"{"version":"9.0.0","status":"unsigned","files":[]}"#;
        assert!(verify(&m, unsigned, &k).is_err());
        // 签过名但文件名会跳出下载目录。
        for name in ["../evil.exe", "a/b.exe", "x.bat", ".exe"] {
            let (m, s) = publish("9.0.0", name, b"MZ");
            assert!(verify(&m, &s, &k).unwrap_err().contains("不正常"), "{name}");
        }
    }

    /// 支持分段请求的本地服务器；`broken` 为前几次下载请求故意断开的次数。
    fn serve(files: Vec<(String, Vec<u8>)>, broken: u32) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/probedock/", listener.local_addr().unwrap());
        let broken = Arc::new(Mutex::new(broken));
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut reader = BufReader::new(conn);
                let (mut path, mut range) = (String::new(), None);
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if path.is_empty() {
                        path = line.split(' ').nth(1).unwrap_or("").to_owned();
                    } else if let Some(r) = line.to_ascii_lowercase().trim().strip_prefix("range: bytes=") {
                        range = r.split_once('-').map(|(a, b)| (a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                    }
                }
                let mut conn = reader.into_inner();
                if range.is_some() {
                    let mut left = broken.lock().unwrap();
                    if *left > 0 {
                        *left -= 1;
                        continue;
                    }
                }
                let found = files.iter().find(|(n, _)| path == format!("/probedock/{n}"));
                let (status, body) = match (found, range) {
                    (None, _) => ("404 Not Found", &b"nope"[..]),
                    (Some((_, d)), Some((a, b))) => ("206 Partial Content", &d[a..=b]),
                    (Some((_, d)), None) => ("200 OK", &d[..]),
                };
                let _ = write!(conn, "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = conn.write_all(body);
            }
        });
        base
    }

    #[test]
    fn downloads_in_chunks_retries_and_checks_the_hash() {
        let k = key().verifying_key().to_bytes();
        let data: Vec<u8> = (0..(CHUNK * 2 + 12345)).map(|i| (i % 251) as u8).collect();
        let (m, s) = publish("9.0.0", FILE, &data);
        let files = |body: Vec<u8>| {
            vec![
                ("manifest.json".to_owned(), m.clone()),
                ("manifest.json.sig".to_owned(), s.clone()),
                (format!("packages/{FILE}"), body),
            ]
        };
        let dir = std::env::temp_dir().join(format!("probedock-update-{}", std::process::id()));
        let client = Client::new(&serve(files(data.clone()), 2));
        let r = client.latest(&k).unwrap().unwrap();
        let seen = Mutex::new(Vec::new());
        let path = client.download(&r, &dir, &|n| seen.lock().unwrap().push(n)).unwrap();
        assert_eq!(fs::read(&path).unwrap(), data);
        assert_eq!(*seen.lock().unwrap(), [0, CHUNK, CHUNK * 2, data.len() as u64]);

        // 服务器上的安装包被替换：大小相同、内容不同。
        fs::remove_file(&path).unwrap();
        let mut bad = data.clone();
        bad[5] ^= 1;
        let client = Client::new(&serve(files(bad), 0));
        assert!(client.download(&r, &dir, &|_| ()).unwrap_err().contains("校验不通过"));
        assert!(fs::read_dir(&dir).unwrap().next().is_none(), "不能留下没通过校验的文件");

        // 还没有发布过，或只有清单没有签名。
        assert!(Client::new(&serve(vec![], 0)).latest(&k).unwrap().is_none());
        let only = vec![("manifest.json".to_owned(), m.clone())];
        assert!(Client::new(&serve(only, 0)).latest(&k).unwrap_err().contains("签名"));
        fs::remove_dir_all(dir).unwrap();
    }

    /// 走真实网络和系统 TLS，CI 在 Windows 上单独运行：cargo test -- --ignored online
    #[test]
    #[ignore = "需要联网"]
    fn online_server_answers() {
        check().unwrap();
    }
}
