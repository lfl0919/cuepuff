//! 闲置自动释放的资源槽：用到时才创建，超过设定时间没人用就释放。
//!
//! 不轮询：资源存在期间只有一个休眠的异步任务，直接睡到「最后一次使用 + 闲置时长」，
//! 醒来确认真的没人用过才释放，否则接着睡剩下的时间。没有资源时连这个任务也不存在。

use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use tokio::sync::watch;

struct State<T> {
    value: Option<T>,
    last_used: Instant,
    /// 是否已有等待释放的任务
    watched: bool,
}

pub struct IdleSlot<T> {
    name: &'static str,
    state: Arc<Mutex<State<T>>>,
    /// 闲置多久后释放；None 表示一直保留
    limit: Arc<watch::Sender<Option<Duration>>>,
    runtime: tokio::runtime::Handle,
}

impl<T> Clone for IdleSlot<T> {
    fn clone(&self) -> Self {
        Self { name: self.name, state: self.state.clone(), limit: self.limit.clone(), runtime: self.runtime.clone() }
    }
}

impl<T: Send + 'static> IdleSlot<T> {
    pub fn new(name: &'static str, limit: Option<Duration>, runtime: tokio::runtime::Handle) -> Self {
        let state = State { value: None, last_used: Instant::now(), watched: false };
        Self { name, state: Arc::new(Mutex::new(state)), limit: Arc::new(watch::Sender::new(limit)), runtime }
    }

    /// 独占使用资源（会阻塞，不要在界面线程调用）。`f` 负责在为空时创建；用完后重新计时。
    pub fn with<R>(&self, f: impl FnOnce(&mut Option<T>) -> R) -> R {
        let mut state = self.state.lock().unwrap();
        let result = f(&mut state.value);
        state.last_used = Instant::now();
        if state.value.is_some() && !state.watched {
            state.watched = true;
            self.runtime.spawn(release_when_idle(self.name, self.state.clone(), self.limit.subscribe()));
        }
        result
    }

    /// 修改闲置时长，对已经创建的资源立即生效
    pub fn set_limit(&self, limit: Option<Duration>) {
        self.limit.send_if_modified(|l| std::mem::replace(l, limit) != limit);
    }

    /// 立即释放
    pub fn clear(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.value = None;
        }
    }
}

async fn release_when_idle<T: Send + 'static>(
    name: &'static str,
    state: Arc<Mutex<State<T>>>,
    mut limit: watch::Receiver<Option<Duration>>,
) {
    loop {
        let wait = limit.borrow_and_update().map(|limit| match state.try_lock() {
            Ok(s) => limit.saturating_sub(s.last_used.elapsed()),
            // 正在使用：过一会儿再看
            Err(TryLockError::WouldBlock) => limit.max(Duration::from_secs(1)),
            Err(TryLockError::Poisoned(_)) => limit,
        });
        if wait == Some(Duration::ZERO) {
            let (state, limit) = (state.clone(), *limit.borrow());
            // 释放大块内存可能要几十毫秒，不占用异步线程
            let done = tokio::task::spawn_blocking(move || {
                let Ok(mut s) = state.lock() else { return true };
                // 等锁期间可能又被用过
                if s.value.is_some() && limit.is_none_or(|l| s.last_used.elapsed() < l) {
                    return false;
                }
                if s.value.take().is_some() {
                    tracing::info!("{name}闲置，已释放");
                }
                s.watched = false;
                true
            });
            if done.await.unwrap_or(true) {
                return;
            }
            continue;
        }
        tokio::select! {
            () = async { tokio::time::sleep(wait.unwrap_or_default()).await }, if wait.is_some() => {}
            changed = limit.changed() => if changed.is_err() { return },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;

    /// 值被释放时强引用数会减少，用它观察资源是否还在
    fn slot(limit: Option<Duration>) -> (IdleSlot<Arc<()>>, Arc<()>) {
        (IdleSlot::new("测试资源", limit, tokio::runtime::Handle::current()), Arc::new(()))
    }

    fn touch(slot: &IdleSlot<Arc<()>>, token: &Arc<()>) {
        slot.with(|v| {
            v.get_or_insert_with(|| token.clone());
        });
    }

    #[tokio::test]
    async fn releases_after_idle_and_recreates() {
        let (slot, token) = slot(Some(MS(300)));
        for _ in 0..2 {
            touch(&slot, &token);
            // 持续使用时不释放
            for _ in 0..3 {
                tokio::time::sleep(MS(150)).await;
                assert_eq!(Arc::strong_count(&token), 2);
                touch(&slot, &token);
            }
            tokio::time::sleep(MS(600)).await;
            assert_eq!(Arc::strong_count(&token), 1, "闲置后应释放");
        }
    }

    #[tokio::test]
    async fn limit_change_applies_immediately() {
        let (slot, token) = slot(None);
        touch(&slot, &token);
        tokio::time::sleep(MS(200)).await;
        assert_eq!(Arc::strong_count(&token), 2, "None 表示一直保留");
        slot.set_limit(Some(Duration::from_secs(3600)));
        tokio::time::sleep(MS(100)).await;
        assert_eq!(Arc::strong_count(&token), 2);
        slot.set_limit(Some(Duration::ZERO));
        tokio::time::sleep(MS(200)).await;
        assert_eq!(Arc::strong_count(&token), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn never_releases_while_in_use() {
        let (slot, token) = slot(Some(MS(50)));
        let (s, t) = (slot.clone(), token.clone());
        tokio::task::spawn_blocking(move || {
            s.with(|v| {
                *v = Some(t.clone());
                std::thread::sleep(MS(400));
                assert_eq!(Arc::strong_count(v.as_ref().unwrap()), 3);
            })
        })
        .await
        .unwrap();
        tokio::time::sleep(MS(400)).await;
        assert_eq!(Arc::strong_count(&token), 1);
    }
}
