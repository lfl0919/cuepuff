//! API Key 存进系统钥匙串（Windows 上是凭据管理器），配置文件里不留明文。
//!
//! 指定了 `DESK_AGENT_HOME` 的调试实例不碰钥匙串，Key 仍在它自己的配置文件里。
//! 钥匙串不可用时也退回配置文件，不会因此用不了。TODO(P3)：Windows 凭据管理器。

use std::sync::Mutex;

/// 已知钥匙串里现在的内容，避免重复写入
static STORED: Mutex<Option<String>> = Mutex::new(None);

pub fn enabled() -> bool {
    cfg!(any(target_os = "macos", windows)) && !cfg!(test) && std::env::var_os("DESK_AGENT_HOME").is_none()
}

/// 读取保存的 Key。应用签名变化后，系统可能会先问用户是否允许。
pub fn load() -> Option<String> {
    if !enabled() {
        return None;
    }
    match backend::get() {
        Ok(key) => {
            *STORED.lock().unwrap() = key.clone();
            key
        }
        Err(e) => {
            tracing::warn!("读取钥匙串失败: {e}");
            None
        }
    }
}

/// 保存 Key（空字符串表示删除）。返回 true 表示已安全存进钥匙串，配置文件里可以不写。
pub fn save(key: &str) -> bool {
    if !enabled() {
        return false;
    }
    let mut stored = STORED.lock().unwrap();
    if stored.as_deref().unwrap_or_default() == key {
        return !key.is_empty();
    }
    let result = if key.is_empty() {
        backend::delete()
    } else {
        // 写完读回来核对，确认无误才让调用方去掉明文
        backend::set(key).and_then(|()| match backend::get()? {
            Some(k) if k == key => Ok(()),
            _ => Err("读回的内容不一致".into()),
        })
    };
    match result {
        Ok(()) => {
            *stored = (!key.is_empty()).then(|| key.to_string());
            !key.is_empty()
        }
        Err(e) => {
            tracing::warn!("写入钥匙串失败，Key 仍保存在配置文件: {e}");
            false
        }
    }
}

#[cfg(target_os = "macos")]
mod backend {
    use security_framework::passwords::{delete_generic_password, get_generic_password, set_generic_password};

    const SERVICE: &str = "com.desk-agent.desk-agent";
    #[cfg(not(test))]
    const ACCOUNT: &str = "llm-api-key";
    #[cfg(test)]
    const ACCOUNT: &str = "unit-test";
    const NOT_FOUND: i32 = -25300;

    pub fn get() -> Result<Option<String>, String> {
        match get_generic_password(SERVICE, ACCOUNT) {
            Ok(bytes) => String::from_utf8(bytes).map(Some).map_err(|e| e.to_string()),
            Err(e) if e.code() == NOT_FOUND => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn set(key: &str) -> Result<(), String> {
        set_generic_password(SERVICE, ACCOUNT, key.as_bytes()).map_err(|e| e.to_string())
    }

    pub fn delete() -> Result<(), String> {
        match delete_generic_password(SERVICE, ACCOUNT) {
            Err(e) if e.code() != NOT_FOUND => Err(e.to_string()),
            _ => Ok(()),
        }
    }

    /// 真实读写钥匙串里一个测试专用的条目。手动运行：cargo test keychain -- --ignored
    #[test]
    #[ignore]
    fn keychain_round_trip() {
        delete().unwrap();
        assert_eq!(get().unwrap(), None);
        set("第一次").unwrap();
        set("sk-覆盖").unwrap();
        assert_eq!(get().unwrap().as_deref(), Some("sk-覆盖"));
        delete().unwrap();
        assert_eq!(get().unwrap(), None);
        delete().unwrap();
    }
}

/// Windows 凭据管理器。内容由系统按当前用户加密
#[cfg(windows)]
mod backend {
    use windows::Win32::Foundation::{ERROR_NOT_FOUND, FILETIME};
    use windows::Win32::Security::Credentials::{
        CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
    };
    use windows::core::{PWSTR, w};

    #[cfg(not(test))]
    const TARGET: windows::core::PCWSTR = w!("CuePuff/llm-api-key");
    #[cfg(test)]
    const TARGET: windows::core::PCWSTR = w!("CuePuff/unit-test");

    pub fn get() -> Result<Option<String>, String> {
        let mut found: *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: 成功时系统返回一块由 CredFree 释放的内存，期间只读取
        unsafe {
            match CredReadW(TARGET, CRED_TYPE_GENERIC, None, &mut found) {
                Err(e) if e.code() == ERROR_NOT_FOUND.to_hresult() => return Ok(None),
                Err(e) => return Err(e.message()),
                Ok(()) => {}
            }
            let c = &*found;
            let bytes = if c.CredentialBlobSize == 0 {
                Vec::new()
            } else {
                std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec()
            };
            CredFree(found.cast());
            String::from_utf8(bytes).map(Some).map_err(|e| e.to_string())
        }
    }

    pub fn set(key: &str) -> Result<(), String> {
        let mut bytes = key.as_bytes().to_vec();
        let mut user: Vec<u16> = "CuePuff".encode_utf16().chain([0]).collect();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(TARGET.0.cast_mut()),
            LastWritten: FILETIME::default(),
            CredentialBlobSize: bytes.len() as u32,
            CredentialBlob: bytes.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            UserName: PWSTR(user.as_mut_ptr()),
            ..Default::default()
        };
        // SAFETY: 结构里的指针在调用期间都有效，系统只读取
        unsafe { CredWriteW(&credential, 0) }.map_err(|e| e.message())
    }

    pub fn delete() -> Result<(), String> {
        // SAFETY: 只删除本程序自己的一条凭据
        match unsafe { CredDeleteW(TARGET, CRED_TYPE_GENERIC, None) } {
            Err(e) if e.code() != ERROR_NOT_FOUND.to_hresult() => Err(e.message()),
            _ => Ok(()),
        }
    }

    /// 真实读写凭据管理器里一个测试专用的条目
    #[test]
    #[ignore]
    fn credential_round_trip() {
        delete().unwrap();
        assert_eq!(get().unwrap(), None);
        set("第一次").unwrap();
        set("sk-覆盖").unwrap();
        assert_eq!(get().unwrap().as_deref(), Some("sk-覆盖"));
        delete().unwrap();
        assert_eq!(get().unwrap(), None);
        delete().unwrap();
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod backend {
    pub fn get() -> Result<Option<String>, String> {
        Ok(None)
    }
    pub fn set(_: &str) -> Result<(), String> {
        Err("这个系统上还不支持".into())
    }
    pub fn delete() -> Result<(), String> {
        Ok(())
    }
}
