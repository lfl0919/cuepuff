//! 任务进行中用户插话的通道。
//!
//! 用户打开输入条时 Agent 停手（两边会抢键盘和焦点），说完后带着这句话继续，不用推倒重来。

use std::time::Duration;

use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// 用户打开输入条却一直没说话时，最多等这么久
const MAX_WAIT: Duration = Duration::from_secs(120);
/// 输入条收起后，等焦点回到原来的应用再动手
const FOCUS_SETTLE: Duration = Duration::from_millis(350);

pub struct Talk {
    inbox: mpsc::UnboundedReceiver<String>,
    typing: watch::Receiver<bool>,
}

impl Talk {
    pub fn new(inbox: mpsc::UnboundedReceiver<String>, typing: watch::Receiver<bool>) -> Self {
        Self { inbox, typing }
    }

    /// 没有插话来源（测试用）
    #[cfg(test)]
    pub fn none() -> Self {
        Self { inbox: mpsc::unbounded_channel().1, typing: watch::channel(false).1 }
    }

    /// 等到下一句插话；不会有插话时永远等待，可放心放进 select
    pub async fn heard(&mut self) -> String {
        match self.inbox.recv().await {
            Some(text) => text,
            None => std::future::pending().await,
        }
    }

    /// 用户正在输入时停下来等，返回这期间说的话。`cancel` 触发时立即返回。
    pub async fn pause(&mut self, cancel: &CancellationToken) -> Vec<String> {
        if *self.typing.borrow() {
            tracing::debug!("用户正在输入，先停手");
            tokio::select! {
                () = cancel.cancelled() => {}
                () = async { let _ = self.typing.wait_for(|typing| !typing).await; } => {
                    tokio::time::sleep(FOCUS_SETTLE).await;
                }
                () = tokio::time::sleep(MAX_WAIT) => {}
            }
        }
        self.drain()
    }

    pub fn drain(&mut self) -> Vec<String> {
        std::iter::from_fn(|| self.inbox.try_recv().ok()).collect()
    }

    /// 任务结束：不再接收，返回没来得及听的话
    pub fn close(&mut self) -> Vec<String> {
        self.inbox.close();
        self.drain()
    }
}
