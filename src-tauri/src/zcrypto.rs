
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const PREFIX: &str = "enc:v1:";
const V2_PREFIX: &str = "enc:v2:";
const KEYRING_SERVICE: &str = "ZCode Credential Encryption";

pub fn node_platform_for<'a>(os: &'a str) -> &'a str {
    match os {
        "windows" => "win32",
        "macos" => "darwin",
        other => other,
    }
}

fn node_os() -> &'static str {
    node_platform_for(std::env::consts::OS)
}

fn pick_username(username: Option<&str>, user: Option<&str>, logname: Option<&str>) -> String {
    username
        .or(user)
        .or(logname)
        .unwrap_or("unknown")
        .to_string()
}

#[cfg(not(windows))]
fn passwd_username() -> Option<String> {
    let out = std::process::Command::new("id")
        .arg("-un")
        .output()
        .ok()?;
    let n = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!n.is_empty()).then_some(n)
}

fn compose_fallback_secret(platform: &str, home: &str, username: &str) -> String {
    format!("zcode-credential-fallback:{}:{}:{}", platform, home, username)
}

pub fn default_secret(home: &Path) -> String {
    if let Ok(s) = std::env::var("ZCODE_CREDENTIAL_SECRET") {
        if !s.is_empty() {
            return s;
        }
    }
    let secret_file = std::env::var("ZCODE_CREDENTIAL_SECRET_FILE")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if let Some(p) = secret_file {
        if let Some(s) = read_secret_file(Path::new(p.trim()), false) {
            return s;
        }
    } else if let Some(s) = managed_secret(&credentials_path(home)) {
        return s;
    }
    #[cfg(windows)]
    let primary = std::env::var("USERNAME").ok();
    #[cfg(not(windows))]
    let primary = passwd_username().or_else(|| std::env::var("USER").ok());
    let username = pick_username(
        primary.as_deref(),
        std::env::var("USER").ok().as_deref(),
        std::env::var("LOGNAME").ok().as_deref(),
    );
    compose_fallback_secret(node_os(), &home.display().to_string(), &username)
}

fn read_secret_file(path: &Path, require_private: bool) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    #[cfg(not(windows))]
    if require_private {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return None;
        }
    }
    #[cfg(windows)]
    let _ = require_private;
    let secret = std::fs::read_to_string(path).ok()?;
    (32..=4096).contains(&secret.len()).then_some(secret)
}

fn managed_secret(creds_path: &Path) -> Option<String> {
    let dir = creds_path.parent()?;
    if dir.join("credential-source").exists() {
        return None;
    }
    if let Ok(raw) = std::fs::read_to_string(creds_path) {
        if raw.contains("enc:v2:os:") {
            return None;
        }
    }
    read_secret_file(&dir.join("credential-secret"), true)
}

fn derive_key(secret: &str) -> [u8; 32] {
    let d = Sha256::digest(secret.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&d);
    out
}

fn key_fingerprint(key: &[u8]) -> String {
    let d = Sha256::digest(key);
    format!("{d:x}")[..24].to_string()
}

fn decrypt_payload(body: &str, key: &[u8; 32]) -> Result<String, String> {
    let parts: Vec<&str> = body.split('.').collect();
    if parts.len() != 3 {
        return Err("加密凭据格式不正确".into());
    }
    let nonce_b = URL_SAFE_NO_PAD.decode(parts[0]).map_err(|e| format!("nonce 解码失败：{e}"))?;
    let tag_b = URL_SAFE_NO_PAD.decode(parts[1]).map_err(|e| format!("tag 解码失败：{e}"))?;
    let ct_b = URL_SAFE_NO_PAD.decode(parts[2]).map_err(|e| format!("密文解码失败：{e}"))?;
    if nonce_b.len() != 12 || tag_b.len() != 16 {
        return Err("加密凭据长度异常".into());
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|e| format!("密钥初始化失败：{e}"))?;
    let mut buf = ct_b.clone();
    buf.extend_from_slice(&tag_b);
    let pt = cipher
        .decrypt(Nonce::from_slice(&nonce_b), buf.as_slice())
        .map_err(|_| "解密失败（密钥不匹配或数据损坏）".to_string())?;
    Ok(String::from_utf8_lossy(&pt).to_string())
}

pub fn decrypt_with_secret(value: &str, secret: &str) -> Result<String, String> {
    let body = value.strip_prefix(PREFIX).ok_or("不是 enc:v1 格式")?;
    decrypt_payload(body, &derive_key(secret))
}

fn decode_key_b64(raw: &str) -> Result<[u8; 32], String> {
    let t = raw.trim();
    let bytes = URL_SAFE_NO_PAD
        .decode(t)
        .or_else(|_| URL_SAFE.decode(t))
        .or_else(|_| STANDARD.decode(t))
        .map_err(|e| format!("系统凭据库密钥解码失败：{e}"))?;
    bytes.try_into().map_err(|_| "系统凭据库密钥长度异常".to_string())
}

fn credentials_path(home: &Path) -> PathBuf {
    crate::store::resolve_data_root(home)
        .join(".zcode")
        .join("v2")
        .join("credentials.json")
}

// ZCode hashes path.resolve(credentials.json); Node normalizes separators and drive casing differs.
fn keyring_paths(path: &Path) -> Vec<String> {
    let mut raws: Vec<String> = vec![path.to_string_lossy().to_string()];
    #[cfg(windows)]
    {
        let raw = raws[0].clone();
        let normalized = raw.replace('/', "\\");
        if normalized != raw {
            raws.push(normalized);
        }
        let mut lowers: Vec<String> = vec![];
        for s in &raws {
            let mut chars: Vec<char> = s.chars().collect();
            if chars.len() >= 2 && chars[1] == ':' && chars[0].is_ascii_uppercase() {
                chars[0] = chars[0].to_ascii_lowercase();
                let lowered: String = chars.into_iter().collect();
                if !raws.contains(&lowered) && !lowers.contains(&lowered) {
                    lowers.push(lowered);
                }
            }
        }
        raws.extend(lowers);
    }
    if let Ok(c) = std::fs::canonicalize(path) {
        let s = c.to_string_lossy().to_string();
        let stripped = s.strip_prefix(r"\\?\").unwrap_or(&s).to_string();
        if !raws.contains(&stripped) {
            raws.push(stripped);
        }
    }
    raws
}

fn keyring_users(path: &Path) -> Vec<String> {
    keyring_paths(path)
        .into_iter()
        .map(|s| {
            let d = Sha256::digest(s.as_bytes());
            format!("{d:x}")
        })
        .collect()
}

fn os_key(home: &Path, fingerprint: &str) -> Result<[u8; 32], String> {
    static CACHE: OnceLock<Mutex<HashMap<String, [u8; 32]>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(key) = cache.lock().ok().and_then(|m| m.get(fingerprint).copied()) {
        return Ok(key);
    }
    let path = credentials_path(home);
    let mut last_err: Option<String> = None;
    for user in keyring_users(&path) {
        let entry = match keyring::Entry::new(KEYRING_SERVICE, &user) {
            Ok(e) => e,
            Err(e) => {
                last_err = Some(format!("打开系统凭据库失败：{e}"));
                continue;
            }
        };
        let secret = match entry.get_password() {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(format!("读取系统凭据库失败：{e}"));
                continue;
            }
        };
        let key = match decode_key_b64(&secret) {
            Ok(k) => k,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        if key_fingerprint(&key) != fingerprint {
            last_err = Some("系统凭据库密钥指纹不匹配".into());
            continue;
        }
        if let Ok(mut m) = cache.lock() {
            m.insert(fingerprint.to_string(), key);
        }
        return Ok(key);
    }
    Err(last_err.unwrap_or_else(|| "无法读取系统凭据库密钥".into()))
}

fn decrypt_v2(
    rest: &str,
    env_key: impl FnOnce() -> [u8; 32],
    os_lookup: &dyn Fn(&str) -> Result<[u8; 32], String>,
) -> Result<String, String> {
    let mut parts = rest.splitn(3, ':');
    let source = parts.next().unwrap_or("");
    let fingerprint = parts.next().ok_or("enc:v2 格式不正确")?;
    let body = parts.next().ok_or("enc:v2 格式不正确")?;
    let fp_ok = fingerprint.len() == 24
        && fingerprint.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    if source.is_empty() || fingerprint.is_empty() || body.is_empty() || !fp_ok {
        return Err("enc:v2 格式不正确".into());
    }
    let key = match source {
        "env" => env_key(),
        "os" => os_lookup(fingerprint)?,
        _ => return Err("enc:v2 来源不支持".into()),
    };
    if key_fingerprint(&key) != fingerprint {
        return Err("enc:v2 密钥指纹不匹配".into());
    }
    decrypt_payload(body, &key)
}

pub struct Crypto {
    home: PathBuf,
    secret: OnceLock<String>,
    /// 同一上下文内同一密文只解密一次（get_state 会对同一字段调用多次）。
    memo: RefCell<HashMap<String, Result<String, String>>>,
}

impl Crypto {
    pub fn new(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
            secret: OnceLock::new(),
            memo: RefCell::new(HashMap::new()),
        }
    }

    fn secret(&self) -> &str {
        self.secret.get_or_init(|| default_secret(&self.home))
    }

    pub fn decrypt(&self, value: &str) -> Result<String, String> {
        if !value.starts_with("enc:") {
            return Ok(value.to_string());
        }
        if let Some(hit) = self.memo.borrow().get(value) {
            return hit.clone();
        }
        let out = if value.starts_with(PREFIX) {
            decrypt_with_secret(value, self.secret())
        } else if let Some(rest) = value.strip_prefix(V2_PREFIX) {
            decrypt_v2(rest, || derive_key(self.secret()), &|fp| os_key(&self.home, fp))
        } else {
            Err("不支持的凭据加密格式".into())
        };
        if out.is_ok() {
            self.memo.borrow_mut().insert(value.to_string(), out.clone());
        }
        out
    }

    pub fn decrypt_opt(&self, value: &str) -> Option<String> {
        self.decrypt(value).ok()
    }

    pub fn identity(&self, creds: &Value) -> Identity {
        identity_with(creds, self)
    }

    /// 一次解密同时产出身份与 has_user_info（与旧 telemetry_user_id 判定一致），避免重复解密。
    pub fn probe(&self, creds: &Value) -> (Identity, bool) {
        let id = identity_with(creds, self);
        let map = match creds.as_object() {
            Some(m) => m,
            None => return (id, false),
        };
        let provider = map
            .get("oauth:active_provider")
            .and_then(|v| v.as_str())
            .and_then(|v| self.decrypt_opt(v))
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "zai".to_string());
        let raw = match map.get(format!("oauth:{provider}:user_info").as_str()).and_then(|v| v.as_str()) {
            Some(v) => v,
            None => return (id, false),
        };
        let plain = match self.decrypt_opt(raw) {
            Some(v) => v,
            None => return (id, false),
        };
        let has = serde_json::from_str::<Value>(&plain).is_ok_and(|info| {
            ["id", "user_id"].iter().any(|k| {
                info.get(*k)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .is_some_and(|s| !s.is_empty())
            })
        });
        (id, has)
    }
}

pub fn decode_jwt(jwt: &str) -> Option<Value> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    if payload.is_empty() {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn jwt_exp_ms(jwt: &str) -> Option<i64> {
    let p = decode_jwt(jwt)?;
    let exp = p.get("exp")?;
    exp.as_i64().or_else(|| exp.as_f64().map(|f| f as i64))
        .map(|s| s.saturating_mul(1000))
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Identity {
    pub provider: String,
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub user_id: Option<String>,
}

impl Identity {
    pub fn label(&self) -> Option<String> {
        self.display_name
            .clone()
            .or_else(|| self.username.clone())
            .or_else(|| self.email.clone())
    }
}

fn identity_with(creds: &Value, ctx: &Crypto) -> Identity {
    let mut id = Identity { provider: "bigmodel".into(), ..Default::default() };
    let map = match creds.as_object() {
        Some(m) => m,
        None => return id,
    };
    if let Some(ap) = map.get("oauth:active_provider").and_then(|v| v.as_str()) {
        let plain = ctx.decrypt(ap).ok();
        if let Some(p) = plain.filter(|p| !p.is_empty()) {
            id.provider = p;
        }
    }
    let ui_key = format!("oauth:{}:user_info", id.provider);
    let ui = map
        .get(ui_key.as_str())
        .and_then(|v| v.as_str())
        .and_then(|v| {
            let plain = ctx.decrypt(v).ok()?;
            serde_json::from_str::<Value>(&plain).ok()
        });
    if let Some(ui) = ui {
        id.username = ui.get("username").and_then(|v| v.as_str()).map(String::from);
        id.display_name = ui.get("displayName").and_then(|v| v.as_str()).map(String::from);
        id.email = ui
            .get("email")
            .and_then(|v| v.as_str())
            .or_else(|| ui.get("rawProfile").and_then(|r| r.get("email")).and_then(|v| v.as_str()))
            .map(String::from);
        if let Some(uid) = ui.get("id").filter(|v| !v.is_null()) {
            id.user_id = uid.as_str().map(String::from).or_else(|| serde_json::to_string(uid).ok());
        }
    }
    if id.user_id.is_none() {
        let at_key = format!("oauth:{}:access_token", id.provider);
        if let Some(at) = map.get(at_key.as_str()).and_then(|v| v.as_str()) {
            let plain = ctx.decrypt(at).ok();
            if let Some(jwt) = plain.as_deref().and_then(decode_jwt) {
                id.user_id = jwt
                    .get("user_id")
                    .or_else(|| jwt.get("sub"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
            }
        }
    }
    id
}

pub fn account_identity(creds: &Value, home: &Path) -> Identity {
    Crypto::new(home).identity(creds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seal_for_test(plain: &str, key: &[u8; 32]) -> String {
        let nonce = [7u8; 12];
        let cipher = Aes256Gcm::new_from_slice(key).unwrap();
        let ct = cipher.encrypt(Nonce::from_slice(&nonce), plain.as_bytes()).unwrap();
        let (data, tag) = ct.split_at(ct.len() - 16);
        format!(
            "{}.{}.{}",
            URL_SAFE_NO_PAD.encode(nonce),
            URL_SAFE_NO_PAD.encode(tag),
            URL_SAFE_NO_PAD.encode(data)
        )
    }

    #[test]
    fn decrypts_v1_and_v2_env_and_rejects_bad_or_unknown() {
        let secret = "unit-test-secret";
        let key = derive_key(secret);
        let fp = key_fingerprint(&key);

        let v1 = format!("enc:v1:{}", seal_for_test("v1-plain", &key));
        assert_eq!(decrypt_with_secret(&v1, secret).unwrap(), "v1-plain");

        let v2 = format!("env:{}:{}", fp, seal_for_test("v2-plain", &key));
        assert_eq!(
            decrypt_v2(&v2, || derive_key(secret), &|_| panic!("os key must not be used")).unwrap(),
            "v2-plain"
        );

        let bad_fp = format!("env:{}:{}", "0".repeat(24), seal_for_test("x", &key));
        assert!(decrypt_v2(&bad_fp, || derive_key(secret), &|_| panic!()).is_err());

        let ctx = Crypto::new(Path::new("."));
        assert!(ctx.decrypt("enc:v9:whatever").is_err());
        assert!(ctx.decrypt("enc:v2:os:not-a-fingerprint:x.y.z").is_err());
        assert_eq!(ctx.decrypt("plain-token").unwrap(), "plain-token");
    }

    #[test]
    fn decrypts_v2_os_branch_via_key_lookup() {
        let key = derive_key("os-unit-key");
        let fp = key_fingerprint(&key);
        let body = seal_for_test("os-plain", &key);
        let lookup = |f: &str| -> Result<[u8; 32], String> {
            if f == fp { Ok(key) } else { Err("no key".into()) }
        };
        let ok = decrypt_v2(
            &format!("os:{}:{}", fp, body),
            || panic!("env key must not be used"),
            &lookup,
        );
        assert_eq!(ok.unwrap(), "os-plain");

        let mismatched = decrypt_v2(
            &format!("os:{}:{}", "0".repeat(24), body),
            || panic!("env key must not be used"),
            &lookup,
        );
        assert!(mismatched.is_err());
        let bogus = decrypt_v2(
            &format!("bogus:{}:{}", fp, body),
            || panic!("env key must not be used"),
            &lookup,
        );
        assert!(bogus.is_err());
    }

    #[test]
    fn resolves_secret_files_and_managed_secret() {
        let dir = std::env::temp_dir().join(format!("zsw-secret-test-{}", uuid::Uuid::new_v4()));
        let v2 = dir.join(".zcode").join("v2");
        std::fs::create_dir_all(&v2).unwrap();
        let secret = "s".repeat(40);

        let env_file = dir.join("env-secret.txt");
        std::fs::write(&env_file, &secret).unwrap();
        assert_eq!(read_secret_file(&env_file, false).as_deref(), Some(secret.as_str()));

        let short = dir.join("short.txt");
        std::fs::write(&short, "short").unwrap();
        assert!(read_secret_file(&short, false).is_none());

        let managed = v2.join("credential-secret");
        std::fs::write(&managed, &secret).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&managed, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let creds = v2.join("credentials.json");
        std::fs::write(&creds, "{}").unwrap();
        assert_eq!(managed_secret(&creds).as_deref(), Some(secret.as_str()));

        std::fs::write(v2.join("credential-source"), "os\n").unwrap();
        assert!(managed_secret(&creds).is_none());

        std::fs::remove_file(v2.join("credential-source")).unwrap();
        std::fs::write(&creds, "{\"x\":\"enc:v2:os:abc\"}").unwrap();
        assert!(managed_secret(&creds).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn keyring_paths_cover_node_normalization() {
        let raw = "D:/Users/Foo/.zcode/v2/credentials.json";
        let paths = keyring_paths(Path::new(raw));
        for want in [
            raw,
            r"D:\Users\Foo\.zcode\v2\credentials.json",
            r"d:/Users/Foo/.zcode/v2/credentials.json",
            r"d:\Users\Foo\.zcode\v2\credentials.json",
        ] {
            assert!(paths.iter().any(|p| p == want), "missing {want}");
        }
        let d = Sha256::digest(raw.as_bytes());
        assert!(keyring_users(Path::new(raw)).contains(&format!("{d:x}")));
    }
}
