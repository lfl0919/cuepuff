//! API Key 存进系统钥匙串，配置文件里不留明文。
//!
//! 指定了 `DESK_AGENT_HOME` 的调试实例不碰钥匙串，Key 仍在它自己的配置文件里。
//! 钥匙串不可用时也退回配置文件，不会因此用不了。TODO(P3)：Windows 凭据管理器。

use std::sync::Mutex;

/// 已知钥匙串里现在的内容，避免重复写入
static STORED: Mutex<Option<String>> = Mutex::new(None);

pub fn enabled() -> bool {
    cfg!(target_os = "macos") && !cfg!(test) && std::env::var_os("DESK_AGENT_HOME").is_none()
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

#[cfg(not(target_os = "macos"))]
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
