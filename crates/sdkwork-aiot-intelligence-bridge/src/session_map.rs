use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

const DEFAULT_MAX_SESSION_MAP_ENTRIES: usize = 10_000;
const ENV_MAX_SESSION_MAP_ENTRIES: &str = "SDKWORK_AIOT_MAX_KERNEL_SESSION_MAP_ENTRIES";

#[derive(Debug, Clone)]
struct SessionMapping {
    kernel_session_id: String,
    last_touched: Instant,
}

#[derive(Debug, Clone)]
pub struct SessionMap {
    inner: Arc<Mutex<HashMap<String, SessionMapping>>>,
    max_entries: usize,
}

impl Default for SessionMap {
    fn default() -> Self {
        let max_entries = std::env::var(ENV_MAX_SESSION_MAP_ENTRIES)
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_SESSION_MAP_ENTRIES)
            .max(1);
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            max_entries,
        }
    }
}

impl SessionMap {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_max_entries(max_entries: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            max_entries: max_entries.max(1),
        }
    }

    pub fn get_kernel_session(&self, xiaozhi_session_id: &str) -> Option<String> {
        self.inner.lock().ok().and_then(|mut guard| {
            let entry = guard.get_mut(xiaozhi_session_id)?;
            entry.last_touched = Instant::now();
            Some(entry.kernel_session_id.clone())
        })
    }

    pub fn put_kernel_session(
        &self,
        xiaozhi_session_id: impl Into<String>,
        kernel_session_id: impl Into<String>,
    ) {
        let xiaozhi_session_id = xiaozhi_session_id.into();
        let kernel_session_id = kernel_session_id.into();
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if !guard.contains_key(&xiaozhi_session_id) {
            while guard.len() >= self.max_entries {
                let oldest = guard
                    .iter()
                    .min_by_key(|(_, entry)| entry.last_touched)
                    .map(|(session_id, _)| session_id.clone());
                let Some(oldest) = oldest else {
                    break;
                };
                if guard.remove(&oldest).is_some() {
                    eprintln!(
                        "sdkwork-aiot-intelligence-bridge kernel_session_evicted reason=capacity xiaozhi_session_id={oldest}"
                    );
                }
            }
        }
        guard.insert(
            xiaozhi_session_id,
            SessionMapping {
                kernel_session_id,
                last_touched: Instant::now(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_map_evicts_oldest_mapping_at_capacity() {
        let map = SessionMap::with_max_entries(2);
        map.put_kernel_session("first", "kernel-first");
        map.put_kernel_session("second", "kernel-second");
        assert_eq!(
            map.get_kernel_session("first").as_deref(),
            Some("kernel-first")
        );
        map.put_kernel_session("third", "kernel-third");
        assert!(map.get_kernel_session("second").is_none());
        assert_eq!(
            map.get_kernel_session("first").as_deref(),
            Some("kernel-first")
        );
        assert_eq!(
            map.get_kernel_session("third").as_deref(),
            Some("kernel-third")
        );
        assert_eq!(map.inner.lock().expect("session map lock").len(), 2);
    }
}
