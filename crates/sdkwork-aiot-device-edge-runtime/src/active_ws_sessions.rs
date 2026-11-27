use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::WebSocketSessionReply;
use sdkwork_aiot_storage::AiotStorageAssociation;

const DEFAULT_MAX_ACTIVE_WS_SESSIONS: usize = 10_000;
const ENV_MAX_ACTIVE_WS_SESSIONS: &str = "SDKWORK_AIOT_MAX_ACTIVE_WS_SESSIONS";

#[derive(Debug)]
struct ActiveWsSession {
    outbound: std::sync::mpsc::SyncSender<Vec<WebSocketSessionReply>>,
    last_touched: Instant,
    association: AiotStorageAssociation,
    session_id: String,
    protocol_version: String,
}

fn max_active_ws_sessions() -> usize {
    std::env::var(ENV_MAX_ACTIVE_WS_SESSIONS)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(DEFAULT_MAX_ACTIVE_WS_SESSIONS)
        .max(1)
}

fn cleanup_session_state(session: &ActiveWsSession) {
    crate::xiaozhi_ws_media_session::remove_session(&session.session_id);
    crate::xiaozhi_mcp_catalog::clear_session(&session.session_id);
}

fn evict_oldest_for_capacity(
    sessions: &mut HashMap<String, ActiveWsSession>,
    max_sessions: usize,
) -> Vec<(String, ActiveWsSession)> {
    let mut evicted = Vec::new();
    while sessions.len() >= max_sessions {
        let oldest = sessions
            .iter()
            .min_by_key(|(_, session)| session.last_touched)
            .map(|(device_id, _)| device_id.clone());
        let Some(device_id) = oldest else {
            break;
        };
        if let Some(session) = sessions.remove(&device_id) {
            evicted.push((device_id, session));
        }
    }
    evicted
}

fn log_capacity_evictions(evicted: Vec<(String, ActiveWsSession)>) {
    for (device_id, session) in evicted {
        cleanup_session_state(&session);
        eprintln!(
            "sdkwork-aiot-device-edge-runtime active_ws_session_evicted reason=capacity device_id={device_id} session_id={}",
            session.session_id
        );
    }
}

fn store() -> &'static Mutex<HashMap<String, ActiveWsSession>> {
    static STORE: OnceLock<Mutex<HashMap<String, ActiveWsSession>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn register_active_ws_session(
    device_id: &str,
    session_id: &str,
    outbound: std::sync::mpsc::SyncSender<Vec<WebSocketSessionReply>>,
    association: AiotStorageAssociation,
) {
    register_active_ws_session_with_limit(
        device_id,
        session_id,
        outbound,
        association,
        max_active_ws_sessions(),
    );
}

fn register_active_ws_session_with_limit(
    device_id: &str,
    session_id: &str,
    outbound: std::sync::mpsc::SyncSender<Vec<WebSocketSessionReply>>,
    association: AiotStorageAssociation,
    max_sessions: usize,
) {
    let Ok(mut guard) = store().lock() else {
        return;
    };
    if let Some(previous) = guard.remove(device_id) {
        cleanup_session_state(&previous);
    }
    let evicted = evict_oldest_for_capacity(&mut guard, max_sessions.max(1));
    log_capacity_evictions(evicted);
    guard.insert(
        device_id.to_string(),
        ActiveWsSession {
            outbound,
            last_touched: Instant::now(),
            association,
            session_id: session_id.to_string(),
            protocol_version: "1".to_string(),
        },
    );
}

pub fn unregister_active_ws_session(device_id: &str) {
    if let Ok(mut guard) = store().lock() {
        if let Some(session) = guard.remove(device_id) {
            cleanup_session_state(&session);
        }
    }
}

/// Unregisters only when the caller still owns the live session.
///
/// A device may reconnect before its previous socket finishes closing; the old
/// guard must not evict the new session.
pub fn unregister_active_ws_session_if(device_id: &str, session_id: &str) {
    if let Ok(mut guard) = store().lock() {
        let matches = guard
            .get(device_id)
            .is_some_and(|session| session.session_id == session_id);
        if matches {
            if let Some(session) = guard.remove(device_id) {
                cleanup_session_state(&session);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WsCommandEnqueueError {
    NoSession,
    QueueFull,
    Disconnected,
}

pub(crate) fn push_ws_command_replies(
    device_id: &str,
    replies: Vec<WebSocketSessionReply>,
) -> Result<(), WsCommandEnqueueError> {
    let Ok(guard) = store().lock() else {
        return Err(WsCommandEnqueueError::Disconnected);
    };
    let Some(session) = guard.get(device_id) else {
        return Err(WsCommandEnqueueError::NoSession);
    };
    match session.outbound.try_send(replies) {
        Ok(()) => Ok(()),
        Err(std::sync::mpsc::TrySendError::Full(_)) => {
            eprintln!(
                "sdkwork-aiot-device-edge-runtime websocket_command_queue_overflow device_id={device_id} session_id={}",
                session.session_id
            );
            Err(WsCommandEnqueueError::QueueFull)
        }
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
            Err(WsCommandEnqueueError::Disconnected)
        }
    }
}

pub fn touch_active_ws_session(device_id: &str) {
    if let Ok(mut guard) = store().lock() {
        if let Some(session) = guard.get_mut(device_id) {
            session.last_touched = Instant::now();
        }
    }
}

pub fn set_active_ws_protocol_version(device_id: &str, protocol_version: &str) {
    if let Ok(mut guard) = store().lock() {
        if let Some(session) = guard.get_mut(device_id) {
            session.protocol_version = protocol_version.to_string();
        }
    }
}

pub fn active_ws_protocol_version(device_id: &str) -> Option<String> {
    store().lock().ok().and_then(|guard| {
        guard
            .get(device_id)
            .map(|session| session.protocol_version.clone())
    })
}

/// Device id and tenant/owner attribution of a live WebSocket session.
///
/// The handshake resolves the device association once; the speech turn reads it
/// back by protocol session id so attribution does not depend on the transport
/// layer carrying the HTTP request.
pub fn association_for_ws_session_id(session_id: &str) -> Option<(String, AiotStorageAssociation)> {
    store().lock().ok().and_then(|guard| {
        guard
            .iter()
            .find(|(_, session)| session.session_id == session_id)
            .map(|(device_id, session)| (device_id.clone(), session.association.clone()))
    })
}

/// Protocol session id of the live WebSocket session for a device, if any.
pub fn active_ws_session_id(device_id: &str) -> Option<String> {
    store().lock().ok().and_then(|guard| {
        guard
            .get(device_id)
            .map(|session| session.session_id.clone())
    })
}

pub fn evict_stale_active_ws_sessions(ttl: Duration) -> usize {
    let Ok(mut guard) = store().lock() else {
        return 0;
    };
    let now = Instant::now();
    let stale: Vec<String> = guard
        .iter()
        .filter(|(_, session)| now.duration_since(session.last_touched) > ttl)
        .map(|(device_id, _)| device_id.clone())
        .collect::<Vec<_>>();
    let evicted = stale.len();
    for device_id in stale {
        if let Some(session) = guard.remove(&device_id) {
            cleanup_session_state(&session);
            eprintln!(
                "sdkwork-aiot-device-edge-runtime active_ws_session_evicted reason=idle device_id={device_id} session_id={}",
                session.session_id
            );
        }
    }
    evicted
}

pub fn active_ws_sessions() -> Vec<(String, AiotStorageAssociation)> {
    store()
        .lock()
        .ok()
        .map(|guard| {
            guard
                .iter()
                .map(|(device_id, session)| (device_id.clone(), session.association.clone()))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
pub fn active_ws_device_ids() -> Vec<String> {
    active_ws_sessions()
        .into_iter()
        .map(|(device_id, _)| device_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_and_push_roundtrip() {
        unregister_active_ws_session("dev-test");
        let (sender, receiver) = std::sync::mpsc::sync_channel(4);
        register_active_ws_session(
            "dev-test",
            "session-test",
            sender,
            AiotStorageAssociation::default(),
        );
        assert_eq!(
            push_ws_command_replies(
                "dev-test",
                vec![WebSocketSessionReply::Text(
                    "{\"type\":\"tts\"}".to_string()
                )],
            ),
            Ok(())
        );
        let replies = receiver.recv().expect("outbound");
        assert_eq!(replies.len(), 1);
        assert!(active_ws_device_ids().contains(&"dev-test".to_string()));
        assert_eq!(
            active_ws_session_id("dev-test").as_deref(),
            Some("session-test")
        );
        assert_eq!(active_ws_protocol_version("dev-test").as_deref(), Some("1"));
        set_active_ws_protocol_version("dev-test", "3");
        assert_eq!(active_ws_protocol_version("dev-test").as_deref(), Some("3"));
        unregister_active_ws_session("dev-test");
    }

    #[test]
    fn bounded_command_queue_rejects_overflow_without_blocking() {
        unregister_active_ws_session("dev-bounded");
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        register_active_ws_session(
            "dev-bounded",
            "session-bounded",
            sender,
            AiotStorageAssociation::default(),
        );
        assert_eq!(
            push_ws_command_replies(
                "dev-bounded",
                vec![WebSocketSessionReply::Text("queued".to_string())],
            ),
            Ok(())
        );
        let started = Instant::now();
        assert_eq!(
            push_ws_command_replies(
                "dev-bounded",
                vec![WebSocketSessionReply::Text("overflow".to_string())],
            ),
            Err(WsCommandEnqueueError::QueueFull)
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        let queued = receiver.recv().expect("queued reply");
        assert!(matches!(
            queued.as_slice(),
            [WebSocketSessionReply::Text(text)] if text == "queued"
        ));
        unregister_active_ws_session("dev-bounded");
        assert!(matches!(
            receiver.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn session_lookup_returns_the_device_attribution() {
        unregister_active_ws_session("dev-attr");
        let (sender, _receiver) = std::sync::mpsc::sync_channel(4);
        let association = AiotStorageAssociation {
            tenant_id: 7,
            organization_id: 8,
            user_id: Some(9),
            ..Default::default()
        };
        register_active_ws_session("dev-attr", "session-attr", sender, association);
        let (device_id, association) =
            association_for_ws_session_id("session-attr").expect("live session");
        assert_eq!(device_id, "dev-attr");
        assert_eq!(association.tenant_id, 7);
        assert_eq!(association.organization_id, 8);
        assert_eq!(association.user_id, Some(9));
        assert!(association_for_ws_session_id("session-missing").is_none());
        unregister_active_ws_session("dev-attr");
    }

    #[test]
    fn capacity_eviction_removes_oldest_and_closes_its_sender() {
        let now = Instant::now();
        let (old_sender, old_receiver) = std::sync::mpsc::sync_channel(4);
        let (new_sender, new_receiver) = std::sync::mpsc::sync_channel(4);
        let mut sessions = HashMap::new();
        for (device_id, session_id, outbound, age) in [
            ("old", "session-old", old_sender, 0),
            ("new", "session-new", new_sender, 1),
        ] {
            sessions.insert(
                device_id.to_string(),
                ActiveWsSession {
                    outbound,
                    last_touched: now + Duration::from_millis(age),
                    association: AiotStorageAssociation::default(),
                    session_id: session_id.to_string(),
                    protocol_version: "1".to_string(),
                },
            );
        }
        let evicted = evict_oldest_for_capacity(&mut sessions, 2);
        assert_eq!(evicted.len(), 1);
        assert_eq!(sessions.len(), 1);
        assert!(sessions.contains_key("new"));
        drop(evicted);
        assert!(old_receiver.recv().is_err());
        drop(new_receiver);
    }

    #[test]
    fn stale_guard_does_not_evict_reconnected_session() {
        unregister_active_ws_session("dev-reconnect");
        let (old_sender, _old_receiver) = std::sync::mpsc::sync_channel(4);
        register_active_ws_session(
            "dev-reconnect",
            "session-old",
            old_sender,
            AiotStorageAssociation::default(),
        );
        let (new_sender, _new_receiver) = std::sync::mpsc::sync_channel(4);
        register_active_ws_session(
            "dev-reconnect",
            "session-new",
            new_sender,
            AiotStorageAssociation::default(),
        );
        unregister_active_ws_session_if("dev-reconnect", "session-old");
        assert_eq!(
            active_ws_session_id("dev-reconnect").as_deref(),
            Some("session-new")
        );
        unregister_active_ws_session_if("dev-reconnect", "session-new");
        assert!(active_ws_session_id("dev-reconnect").is_none());
    }
}
