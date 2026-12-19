//! 在 span 上记录 `duration_ms` 的守卫。

use std::time::Instant;

use tracing::Span;

/// 在 span 上记录 `duration_ms` 的守卫。
///
/// 正常返回、`?` 提前返回、future 被取消（Drop）三条路径都会走到 `Drop`，因此
/// 不必在每个返回点手写一次耗时记录——少一处遗漏，日志里的 `duration_ms` 就少一处空洞。
pub(crate) struct DurationTimer {
    span: Span,
    started: Instant,
}

impl DurationTimer {
    /// 开始计时；`span` 必须有 `duration_ms` 字段（声明为
    /// `tracing::field::Empty`），否则记录会被静默丢弃。
    pub(crate) fn new(span: Span) -> Self {
        Self { span, started: Instant::now() }
    }
}

impl Drop for DurationTimer {
    fn drop(&mut self) {
        let millis = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.span.record("duration_ms", millis);
    }
}
