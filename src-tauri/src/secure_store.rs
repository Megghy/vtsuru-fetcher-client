use std::fs;
use std::path::{Path, PathBuf};

use crate::paths::get_app_data_dir;

const VAULT_DIR_NAME: &str = "vault";
const VAULT_MAGIC_DPAPI: &[u8; 4] = b"VTV1";
#[cfg(not(windows))]
const VAULT_MAGIC_FALLBACK: &[u8; 4] = b"VTV2";
const VAULT_ENTROPY: &[u8] = b"live.vtsuru.fetcher.client.vault.v1";

fn validate_secret_key(key: &str) -> Result<&str, String> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err("凭据键名长度无效".to_string());
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(format!("凭据键名包含非法字符: {trimmed}"));
    }
    Ok(trimmed)
}

fn secret_file_path(base_dir: &Path, key: &str) -> Result<PathBuf, String> {
    let valid = validate_secret_key(key)?;
    Ok(base_dir.join(format!("{valid}.bin")))
}

fn default_vault_dir() -> PathBuf {
    get_app_data_dir().join(VAULT_DIR_NAME)
}

#[cfg(windows)]
fn protect_bytes(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let data_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plaintext.len()).map_err(|_| "凭据数据过大".to_string())?,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: VAULT_ENTROPY.len() as u32,
        pbData: VAULT_ENTROPY.as_ptr() as *mut u8,
    };
    let mut data_out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };

    let ok = unsafe {
        CryptProtectData(
            &data_in,
            ptr::null(),
            &entropy,
            ptr::null_mut(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut data_out,
        )
    };
    if ok == 0 {
        return Err("Windows DPAPI 加密凭据失败".to_string());
    }

    let encrypted = unsafe {
        let slice = std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize);
        let vec = slice.to_vec();
        LocalFree(data_out.pbData as *mut _);
        vec
    };

    let mut out = Vec::with_capacity(VAULT_MAGIC_DPAPI.len() + encrypted.len());
    out.extend_from_slice(VAULT_MAGIC_DPAPI);
    out.extend_from_slice(&encrypted);
    Ok(out)
}

#[cfg(windows)]
fn unprotect_bytes(blob: &[u8]) -> Result<Vec<u8>, String> {
    use std::ptr;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    if blob.len() <= VAULT_MAGIC_DPAPI.len() || &blob[..4] != VAULT_MAGIC_DPAPI {
        return Err("加密凭据文件头无效".to_string());
    }
    let payload = &blob[4..];
    let data_in = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(payload.len()).map_err(|_| "凭据密文过大".to_string())?,
        pbData: payload.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: VAULT_ENTROPY.len() as u32,
        pbData: VAULT_ENTROPY.as_ptr() as *mut u8,
    };
    let mut data_out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };

    let ok = unsafe {
        CryptUnprotectData(
            &data_in,
            ptr::null_mut(),
            &entropy,
            ptr::null_mut(),
            ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut data_out,
        )
    };
    if ok == 0 {
        return Err("Windows DPAPI 解密凭据失败（可能切换了系统用户或文件已损坏）".to_string());
    }

    let decrypted = unsafe {
        let slice = std::slice::from_raw_parts(data_out.pbData, data_out.cbData as usize);
        let vec = slice.to_vec();
        LocalFree(data_out.pbData as *mut _);
        vec
    };
    Ok(decrypted)
}

#[cfg(not(windows))]
fn derive_fallback_key() -> [u8; 16] {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    hasher.update(VAULT_ENTROPY);
    hasher.update(std::env::var("USER").unwrap_or_default().as_bytes());
    hasher.update(std::env::var("HOME").unwrap_or_default().as_bytes());
    let digest = hasher.finalize();
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest[..16]);
    key
}

#[cfg(not(windows))]
fn protect_bytes(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
    use rand::RngCore;
    use sha2::{Digest, Sha256};

    type Aes128CbcEnc = cbc::Encryptor<aes::Aes128>;
    let key = derive_fallback_key();
    let mut iv = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut iv);

    let mut buf = vec![0u8; plaintext.len() + 16];
    buf[..plaintext.len()].copy_from_slice(plaintext);
    let cipher = Aes128CbcEnc::new(&key.into(), &iv.into())
        .encrypt_padded_mut::<Pkcs7>(&mut buf, plaintext.len())
        .map_err(|_| "加密凭据失败".to_string())?;

    let mut mac = Sha256::new();
    mac.update(VAULT_MAGIC_FALLBACK);
    mac.update(&key);
    mac.update(&iv);
    mac.update(cipher);
    let digest = mac.finalize();

    let mut out = Vec::with_capacity(4 + 16 + 32 + cipher.len());
    out.extend_from_slice(VAULT_MAGIC_FALLBACK);
    out.extend_from_slice(&iv);
    out.extend_from_slice(&digest);
    out.extend_from_slice(cipher);
    Ok(out)
}

#[cfg(not(windows))]
fn unprotect_bytes(blob: &[u8]) -> Result<Vec<u8>, String> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    use sha2::{Digest, Sha256};

    type Aes128CbcDec = cbc::Decryptor<aes::Aes128>;
    if blob.len() <= 52 || &blob[..4] != VAULT_MAGIC_FALLBACK {
        return Err("加密凭据文件头无效".to_string());
    }
    let key = derive_fallback_key();
    let iv: [u8; 16] = blob[4..20].try_into().map_err(|_| "凭据 IV 无效")?;
    let expected_mac = &blob[20..52];
    let ciphertext = &blob[52..];

    let mut mac = Sha256::new();
    mac.update(VAULT_MAGIC_FALLBACK);
    mac.update(&key);
    mac.update(&iv);
    mac.update(ciphertext);
    let actual_mac = mac.finalize();
    if actual_mac.as_slice() != expected_mac {
        return Err("凭据完整性校验失败".to_string());
    }

    let mut buf = ciphertext.to_vec();
    let plain = Aes128CbcDec::new(&key.into(), &iv.into())
        .decrypt_padded_mut::<Pkcs7>(&mut buf)
        .map_err(|_| "解密凭据失败".to_string())?;
    Ok(plain.to_vec())
}

fn save_secret_in_dir(base_dir: &Path, key: &str, plaintext: &str) -> Result<(), String> {
    fs::create_dir_all(base_dir).map_err(|e| format!("创建凭据目录失败: {e}"))?;
    let path = secret_file_path(base_dir, key)?;
    let encrypted = protect_bytes(plaintext.as_bytes())?;

    let tmp_path = path.with_extension("bin.tmp");
    fs::write(&tmp_path, &encrypted).map_err(|e| format!("写入加密凭据失败: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }

    if path.exists() {
        let _ = fs::remove_file(&path);
    }
    fs::rename(&tmp_path, &path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("保存加密凭据失败: {e}")
    })
}

fn load_secret_in_dir(base_dir: &Path, key: &str) -> Result<Option<String>, String> {
    let path = secret_file_path(base_dir, key)?;
    if !path.exists() {
        return Ok(None);
    }
    let blob = fs::read(&path).map_err(|e| format!("读取加密凭据失败: {e}"))?;
    let decrypted = unprotect_bytes(&blob)?;
    let text = String::from_utf8(decrypted).map_err(|e| format!("凭据编码无效: {e}"))?;
    Ok(Some(text))
}

fn delete_secret_in_dir(base_dir: &Path, key: &str) -> Result<(), String> {
    let path = secret_file_path(base_dir, key)?;
    if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("删除凭据失败: {e}"))?;
    }
    Ok(())
}

pub fn save_secret(key: &str, plaintext: &str) -> Result<(), String> {
    save_secret_in_dir(&default_vault_dir(), key, plaintext)
}

pub fn load_secret(key: &str) -> Result<Option<String>, String> {
    load_secret_in_dir(&default_vault_dir(), key)
}

pub fn delete_secret(key: &str) -> Result<(), String> {
    delete_secret_in_dir(&default_vault_dir(), key)
}

pub fn has_secret(key: &str) -> bool {
    secret_file_path(&default_vault_dir(), key)
        .map(|p| p.exists())
        .unwrap_or(false)
}

#[tauri::command]
pub fn vault_has_secret(key: String) -> bool {
    has_secret(&key)
}

#[tauri::command]
pub fn vault_delete_secret(key: String) -> Result<(), String> {
    delete_secret(&key)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_encrypted_on_disk() {
        let dir = std::env::temp_dir().join(format!("vtsuru_vault_test_{}", uuid::Uuid::new_v4()));
        let secret = r#"{"music_u":"SUPER_SECRET_TOKEN_987654321","csrf":"abcd1234"}"#;

        save_secret_in_dir(&dir, "netease_test", secret).expect("save should succeed");
        let raw_disk = fs::read(dir.join("netease_test.bin")).expect("file should exist");
        assert!(
            !raw_disk
                .windows(b"SUPER_SECRET_TOKEN".len())
                .any(|w| w == b"SUPER_SECRET_TOKEN"),
            "ciphertext on disk must not contain plaintext"
        );

        let loaded = load_secret_in_dir(&dir, "netease_test")
            .expect("load should succeed")
            .expect("secret should exist");
        assert_eq!(loaded, secret);

        delete_secret_in_dir(&dir, "netease_test").expect("delete should succeed");
        assert!(load_secret_in_dir(&dir, "netease_test")
            .expect("load after delete should succeed")
            .is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_path_traversal_keys() {
        assert!(validate_secret_key("../evil").is_err());
        assert!(validate_secret_key("a/b").is_err());
        assert!(validate_secret_key("").is_err());
        assert!(validate_secret_key("netease_music").is_ok());
    }
}
