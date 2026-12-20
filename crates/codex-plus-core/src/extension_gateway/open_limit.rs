//! 仅限主动声明 maxConcurrentOpens 的请求。进入流式转发后即释放，取消也走 Drop。
use std::sync::Mutex;
use tokio::sync::{Notify, Semaphore};

use super::RequestLimits;

const MAX: usize = 64;
static GATE: Gate = Gate::new();

struct Gate {
    // 下标为声明的上限减一。固定大小，不允许脚本动态分配任意多个队列。
    active: Mutex<[usize; MAX]>,
    released: Notify,
    waiting: Semaphore,
}

pub(crate) struct Permit<'a> {
    gate: &'a Gate,
    index: usize,
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.gate.active.lock().unwrap_or_else(|err| err.into_inner())[self.index] -= 1;
        self.gate.released.notify_waiters();
    }
}

impl Gate {
    const fn new() -> Self {
        Self {
            active: Mutex::new([0; MAX]),
            released: Notify::const_new(),
            waiting: Semaphore::const_new(MAX),
        }
    }

    fn try_enter(&self, max: usize) -> Option<Permit<'_>> {
        let mut active = self.active.lock().unwrap_or_else(|err| err.into_inner());
        let limit = active.iter().position(|&n| n > 0).map_or(max, |i| max.min(i + 1));
        if active.iter().sum::<usize>() >= limit {
            return None;
        }
        active[max - 1] += 1;
        Some(Permit { gate: self, index: max - 1 })
    }

    async fn enter(&self, max: usize, can_wait: bool) -> Result<Permit<'_>, &'static str> {
        if !(1..=MAX).contains(&max) {
            return Err("网关拓展设置的并发上限无效");
        }
        if let Some(permit) = self.try_enter(max) {
            return Ok(permit);
        }
        if !can_wait {
            return Err("已达到网关拓展设置的并发上限");
        }
        let _queue = self.waiting.try_acquire().map_err(|_| "网关拓展的等待队列已满")?;
        loop {
            // 先订阅再检查。等待的总时限由外层 openTimeoutMs 覆盖。
            let released = self.released.notified();
            if let Some(permit) = self.try_enter(max) {
                return Ok(permit);
            }
            released.await;
        }
    }
}

impl RequestLimits {
    pub(crate) async fn enter(self) -> Result<Option<Permit<'static>>, &'static str> {
        match self.max_concurrent_opens {
            Some(max) => GATE.enter(max, self.open_timeout.is_some()).await.map(Some),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn active_cap_cannot_be_relaxed_and_cancel_frees_waiters() {
        let gate = Gate::new();
        let first = gate.enter(2, false).await.unwrap();
        let second = gate.enter(4, false).await.unwrap();
        assert!(gate.enter(64, false).await.is_err());
        assert!(tokio::time::timeout(Duration::from_millis(10), gate.enter(4, true)).await.is_err());
        assert_eq!(gate.waiting.available_permits(), MAX);
        drop(first);
        let third = gate.enter(4, false).await.unwrap();
        assert!(gate.enter(1, false).await.is_err());
        let unblock = async {
            tokio::task::yield_now().await;
            drop((second, third));
        };
        let (permit, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(gate.enter(1, true), unblock)
        }).await.unwrap();
        drop(permit.unwrap());
        assert_eq!(*gate.active.lock().unwrap(), [0; MAX]);
    }

    #[tokio::test]
    async fn full_queue_or_invalid_caps_do_not_open_an_upstream_request() {
        let gate = Gate::new();
        let _permit = gate.enter(1, false).await.unwrap();
        let _queue = gate.waiting.acquire_many(MAX as u32).await.unwrap();
        assert_eq!(gate.enter(1, true).await.err(), Some("网关拓展的等待队列已满"));
        for limit in [0, MAX + 1] {
            assert_eq!(gate.enter(limit, true).await.err(), Some("网关拓展设置的并发上限无效"));
        }
    }
}
