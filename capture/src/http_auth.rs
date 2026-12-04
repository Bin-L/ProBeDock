use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::PORT;

fn token_path() -> io::Result<PathBuf> {
    let user_dir = if cfg!(windows) {
        std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Tracebench"))
    } else {
        std::env::var_os("HOME").map(|dir| PathBuf::from(dir).join(".tracebench"))
    };
    user_dir
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("http-token"))
        .ok_or_else(|| io::Error::other("找不到 ProbeDock 的本机用户数据目录"))
}

fn read_token(path: &Path) -> io::Result<String> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() != 64 {
        return Err(io::Error::other("ProbeDock 本机访问令牌格式无效"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "ProbeDock 本机访问令牌须仅对当前用户可读写",
            ));
        }
    }
    let token = fs::read_to_string(path)?;
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("ProbeDock 本机访问令牌格式无效"));
    }
    Ok(token)
}

pub fn load_token() -> io::Result<String> {
    read_token(&token_path()?)
}

pub fn load_or_create_token() -> io::Result<String> {
    load_or_create_token_at(&token_path()?)
}

#[cfg(windows)]
fn fill_random(bytes: &mut [u8; 32]) -> io::Result<()> {
    use windows_sys::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    // The system provider accepts a null handle and writes only into this buffer.
    let status = unsafe {
        BCryptGenRandom(
            std::ptr::null_mut(),
            bytes.as_mut_ptr(),
            bytes.len() as u32,
            BCRYPT_USE_SYSTEM_PREFERRED_RNG,
        )
    };
    if status < 0 {
        return Err(io::Error::other("生成 ProbeDock 本机访问令牌失败"));
    }
    Ok(())
}

#[cfg(not(windows))]
fn fill_random(bytes: &mut [u8; 32]) -> io::Result<()> {
    use std::io::Read;
    fs::File::open("/dev/urandom")?.read_exact(bytes)
}

fn load_or_create_token_at(path: &Path) -> io::Result<String> {
    match read_token(path) {
        Ok(token) => return Ok(token),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    fs::create_dir_all(path.parent().expect("token path has a parent"))?;
    let mut bytes = [0u8; 32];
    fill_random(&mut bytes)?;
    let token = bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let temp = path.with_file_name(format!(
        ".probedock-token-{}-{time}.tmp",
        std::process::id()
    ));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&temp)?;
    let written = file
        .write_all(token.as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = written.and_then(|_| fs::rename(&temp, path)) {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    Ok(token)
}

pub fn authorize(
    method: &str,
    host: &str,
    origin: Option<&str>,
    content_type: Option<&str>,
    authorization: Option<&str>,
    token: &str,
) -> Result<(), (&'static str, &'static str)> {
    let host_ok = host == format!("127.0.0.1:{PORT}") || host == format!("localhost:{PORT}");
    if !host_ok || origin.is_some_and(|o| o != format!("http://{host}")) {
        return Err(("403 Forbidden", "请求来源无效"));
    }
    if method == "GET" {
        return Ok(());
    }
    if !content_type.is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"))
    }) {
        return Err(("415 Unsupported Media Type", "写请求需要 application/json"));
    }
    let matches_token = authorization
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|value| {
            value.len() == token.len()
                && value
                    .bytes()
                    .zip(token.bytes())
                    .fold(0, |diff, (a, b)| diff | (a ^ b))
                    == 0
        });
    if !matches_token {
        return Err((
            "401 Unauthorized",
            "需要 ProbeDock 本机访问令牌。请重新打开授权浏览器地址。",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_token_is_persistent_and_well_formed() {
        let dir = std::env::temp_dir().join(format!("probedock-token-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("token");
        let generated = load_or_create_token_at(&path).unwrap();
        assert!(generated.len() == 64 && generated.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(load_or_create_token_at(&path).unwrap(), generated);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn writes_require_trusted_origin_json_and_matching_token() {
        let host = format!("127.0.0.1:{PORT}");
        let origin = format!("http://{host}");
        let token = "test-token";
        let json = Some("application/json; charset=utf-8");
        let auth = Some("Bearer test-token");
        assert!(authorize("GET", &host, None, None, None, token).is_ok());
        assert!(authorize("POST", &host, None, json, auth, token).is_ok());
        assert!(authorize("POST", &host, Some(&origin), json, auth, token).is_ok());
        assert_eq!(
            authorize("POST", &host, None, json, None, token)
                .unwrap_err()
                .0,
            "401 Unauthorized"
        );
        assert_eq!(
            authorize("POST", &host, None, json, Some("Bearer wrong"), token)
                .unwrap_err()
                .0,
            "401 Unauthorized"
        );
        assert_eq!(
            authorize("POST", &host, Some("null"), json, auth, token)
                .unwrap_err()
                .0,
            "403 Forbidden"
        );
        assert_eq!(
            authorize("POST", &host, None, Some("text/plain"), auth, token)
                .unwrap_err()
                .0,
            "415 Unsupported Media Type"
        );
    }
}
