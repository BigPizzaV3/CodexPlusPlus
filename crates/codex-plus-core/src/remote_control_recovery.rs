use crate::settings::{RelayProfile, atomic_write, lock_json_file};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const STATE_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRemoteControlRecovery {
    pub thread_id: String,
    pub profile_id: String,
    pub target_provider: String,
    pub config_generation: String,
    pub created_at: i64,
}

impl PendingRemoteControlRecovery {
    /// 同一配置重复上报时保留首次时间，不把重试当作新的归属。
    pub fn same_target(&self, other: &Self) -> bool {
        self.thread_id == other.thread_id
            && self.profile_id == other.profile_id
            && self.target_provider == other.target_provider
            && self.config_generation == other.config_generation
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PendingRemoteControlRecoveryState {
    #[serde(default = "state_version")]
    version: u32,
    #[serde(default)]
    requests: Vec<PendingRemoteControlRecovery>,
}

fn state_version() -> u32 {
    STATE_VERSION
}

pub fn config_generation(profile: &RelayProfile, target_provider: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(profile.id.trim().as_bytes());
    digest.update([0]);
    digest.update(profile.config_contents.as_bytes());
    digest.update([0]);
    digest.update(target_provider.trim().as_bytes());
    format!("{:x}", digest.finalize())
}

pub fn load_pending_remote_control_recoveries(
    path: Option<&Path>,
) -> anyhow::Result<Vec<PendingRemoteControlRecovery>> {
    let path = pending_path(path);
    let _guard = lock_json_file(&path)?;
    Ok(load_state(&path)?.requests)
}

pub fn enqueue_pending_remote_control_recovery(
    path: Option<&Path>,
    request: PendingRemoteControlRecovery,
) -> anyhow::Result<PendingRemoteControlRecovery> {
    validate_request(&request)?;
    let path = pending_path(path);
    let _guard = lock_json_file(&path)?;
    let mut state = load_state(&path)?;
    // The first observed profile/provider snapshot is authoritative. Retries for the same
    // thread must not overwrite it after the user switches relay profiles.
    if let Some(existing) = state
        .requests
        .iter()
        .find(|existing| existing.thread_id == request.thread_id)
    {
        return Ok(existing.clone());
    }
    state.requests.push(request.clone());
    save_state(&path, &state)?;
    Ok(request)
}

pub fn complete_pending_remote_control_recovery(
    path: Option<&Path>,
    thread_id: &str,
) -> anyhow::Result<()> {
    complete_request(path, thread_id, None)
}

/// 旧启动器的收尾可能晚于另一个进程的新一轮入队。仅移除本次实际处理的请求。
pub fn complete_matching_remote_control_recovery(
    path: Option<&Path>,
    request: &PendingRemoteControlRecovery,
) -> anyhow::Result<()> {
    complete_request(path, &request.thread_id, Some(request))
}

fn complete_request(
    path: Option<&Path>,
    thread_id: &str,
    expected: Option<&PendingRemoteControlRecovery>,
) -> anyhow::Result<()> {
    let path = pending_path(path);
    let _guard = lock_json_file(&path)?;
    let mut state = load_state(&path)?;
    if let Some(expected) = expected {
        anyhow::ensure!(
            state
                .requests
                .iter()
                .all(|item| item.thread_id != thread_id || item == expected),
            "remote control recovery request changed before completion"
        );
    }
    let original_len = state.requests.len();
    state
        .requests
        .retain(|request| request.thread_id != thread_id);
    if state.requests.len() == original_len {
        return Ok(());
    }
    save_state(&path, &state)
}

fn pending_path(path: Option<&Path>) -> PathBuf {
    path.map(Path::to_path_buf)
        .unwrap_or_else(crate::paths::default_pending_remote_control_recovery_path)
}

fn load_state(path: &Path) -> anyhow::Result<PendingRemoteControlRecoveryState> {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(state) => Ok(state),
            Err(_) => {
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos();
                let corrupt_path = path.with_file_name(format!(
                    "{}.corrupt-{}-{timestamp}",
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("pending.json"),
                    std::process::id()
                ));
                let _ = std::fs::rename(path, corrupt_path);
                Ok(PendingRemoteControlRecoveryState {
                    version: STATE_VERSION,
                    requests: Vec::new(),
                })
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(PendingRemoteControlRecoveryState {
                version: STATE_VERSION,
                requests: Vec::new(),
            })
        }
        Err(error) => Err(error.into()),
    }
}

fn save_state(path: &Path, state: &PendingRemoteControlRecoveryState) -> anyhow::Result<()> {
    if state.requests.is_empty() {
        match std::fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
    atomic_write(path, serde_json::to_string_pretty(state)?.as_bytes())
}

fn validate_request(request: &PendingRemoteControlRecovery) -> anyhow::Result<()> {
    if request.thread_id.trim().is_empty() || request.thread_id.len() > 128 {
        anyhow::bail!("Remote Control recovery requires a valid thread id");
    }
    if request.profile_id.trim().is_empty() || request.target_provider.trim().is_empty() {
        anyhow::bail!("Remote Control recovery requires profile and provider provenance");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn request(thread_id: &str) -> PendingRemoteControlRecovery {
        PendingRemoteControlRecovery {
            thread_id: thread_id.to_string(),
            profile_id: "official-mix".to_string(),
            target_provider: "custom".to_string(),
            config_generation: "generation".to_string(),
            created_at: 1,
        }
    }

    #[test]
    fn pending_recovery_state_deduplicates_and_completes_by_thread() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pending.json");
        let first = enqueue_pending_remote_control_recovery(Some(&path), request("one")).unwrap();
        let mut retry = request("one");
        retry.created_at += 1;
        assert!(first.same_target(&retry));
        assert_eq!(
            enqueue_pending_remote_control_recovery(Some(&path), retry).unwrap(),
            first
        );
        let mut replacement = request("one");
        replacement.profile_id = "another-profile".to_string();
        replacement.target_provider = "another-provider".to_string();
        replacement.config_generation = "new-generation".to_string();
        let actual =
            enqueue_pending_remote_control_recovery(Some(&path), replacement.clone()).unwrap();
        assert_eq!(actual, first);
        assert!(!actual.same_target(&replacement));
        enqueue_pending_remote_control_recovery(Some(&path), request("two")).unwrap();

        assert_eq!(
            load_pending_remote_control_recoveries(Some(&path)).unwrap(),
            vec![request("one"), request("two")]
        );

        complete_pending_remote_control_recovery(Some(&path), "one").unwrap();
        assert_eq!(
            load_pending_remote_control_recoveries(Some(&path)).unwrap(),
            vec![request("two")]
        );
        complete_pending_remote_control_recovery(Some(&path), "two").unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn concurrent_enqueue_returns_one_authoritative_target() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pending.json");
        let barrier = std::sync::Barrier::new(2);
        let enqueue = |provider: &str| {
            let mut candidate = request("mobile");
            candidate.target_provider = provider.to_owned();
            barrier.wait();
            let queued =
                enqueue_pending_remote_control_recovery(Some(&path), candidate.clone()).unwrap();
            (queued.same_target(&candidate), queued)
        };
        let (a, b) = std::thread::scope(|scope| {
            let first = scope.spawn(|| enqueue("a"));
            let second = enqueue("b");
            (first.join().unwrap(), second)
        });
        assert_ne!(a.0, b.0, "只有获胜的配置可以更新目录");
        assert_eq!(a.1, b.1);
        assert_eq!(
            load_pending_remote_control_recoveries(Some(&path)).unwrap(),
            [a.1]
        );
    }

    #[test]
    fn delayed_completion_cannot_remove_a_new_request_for_the_same_thread() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pending.json");
        let old = enqueue_pending_remote_control_recovery(Some(&path), request("one")).unwrap();
        complete_matching_remote_control_recovery(Some(&path), &old).unwrap();
        let mut new = old.clone();
        new.created_at += 1;
        enqueue_pending_remote_control_recovery(Some(&path), new.clone()).unwrap();
        assert!(complete_matching_remote_control_recovery(Some(&path), &old).is_err());
        assert_eq!(
            load_pending_remote_control_recoveries(Some(&path)).unwrap(),
            [new.clone()]
        );
        complete_matching_remote_control_recovery(Some(&path), &new).unwrap();
        complete_matching_remote_control_recovery(Some(&path), &new).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn corrupt_pending_recovery_state_is_quarantined() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("pending.json");
        std::fs::write(&path, "{broken").unwrap();

        assert!(
            load_pending_remote_control_recoveries(Some(&path))
                .unwrap()
                .is_empty()
        );
        assert!(!path.exists());
        assert!(std::fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("pending.json.corrupt-")
        }));
    }
}
