//! 二次启动写下的「请显示窗口」请求，和用户关窗之间的先后（#3955）。
//!
//! 第二个实例只往文件里写一条请求，主进程轮询到了才显示窗口。用户在这段时间里关了窗口，
//! 迟到的请求就不该再把窗口弹回来。这里不比较时间戳：系统时钟回拨会让之后的正常请求一直被当成过期。
//! 关窗时直接把文件里现有的请求记成「已处理」，已经派发到主线程的则按关窗次数作废。

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub(crate) struct ActivationRequests {
    /// 最后一条已处理（或已作废）的请求内容。
    seen: Mutex<Vec<u8>>,
    /// 用户关窗（收进托盘）的次数。
    hides: AtomicU64,
}

/// 一条待显示的请求；显示前用 [`ActivationRequests::is_current`] 再核对一次。
#[derive(Clone, Copy)]
pub(crate) struct PendingActivation {
    hides: u64,
}

impl ActivationRequests {
    pub(crate) const fn new() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
            hides: AtomicU64::new(0),
        }
    }

    fn mark_seen(&self, request: Vec<u8>) -> bool {
        let mut seen = self.seen.lock().unwrap_or_else(|error| error.into_inner());
        if request.is_empty() || *seen == request {
            return false;
        }
        *seen = request;
        true
    }

    /// 启动时文件里残留的旧请求不算数。
    pub(crate) fn ignore_existing(&self, read: impl FnOnce() -> Vec<u8>) {
        self.mark_seen(read());
    }

    /// 有没处理过的新请求就取走。关窗次数要在读文件之前记下，读完之后才关的窗才能识别出来。
    pub(crate) fn take_new(&self, read: impl FnOnce() -> Vec<u8>) -> Option<PendingActivation> {
        let hides = self.hides.load(Ordering::SeqCst);
        self.mark_seen(read()).then_some(PendingActivation { hides })
    }

    /// 用户关了窗口：此前写下的请求全部作废。
    pub(crate) fn note_hidden(&self, read: impl FnOnce() -> Vec<u8>) {
        self.hides.fetch_add(1, Ordering::SeqCst);
        self.mark_seen(read());
    }

    /// 取走请求之后用户没有再关过窗口。
    pub(crate) fn is_current(&self, pending: PendingActivation) -> bool {
        self.hides.load(Ordering::SeqCst) == pending.hides
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_written_before_hide_is_dropped() {
        let requests = ActivationRequests::new();
        requests.note_hidden(|| b"100".to_vec());
        assert!(requests.take_new(|| b"100".to_vec()).is_none());
    }

    #[test]
    fn request_taken_before_hide_is_no_longer_current() {
        let requests = ActivationRequests::new();
        let pending = requests.take_new(|| b"100".to_vec()).unwrap();
        assert!(requests.is_current(pending));
        requests.note_hidden(|| b"100".to_vec());
        assert!(!requests.is_current(pending), "已派发到主线程的请求也要作废");
    }

    #[test]
    fn request_after_hide_still_opens_even_if_the_clock_went_back() {
        let requests = ActivationRequests::new();
        requests.note_hidden(|| b"200".to_vec());
        let pending = requests.take_new(|| b"150".to_vec()).unwrap();
        assert!(requests.is_current(pending));
    }

    #[test]
    fn each_request_is_taken_once_and_leftovers_are_ignored() {
        let requests = ActivationRequests::new();
        requests.ignore_existing(|| b"1".to_vec());
        assert!(requests.take_new(|| b"1".to_vec()).is_none());
        assert!(requests.take_new(Vec::new).is_none());
        assert!(requests.take_new(|| b"2".to_vec()).is_some());
        assert!(requests.take_new(|| b"2".to_vec()).is_none());
    }
}
