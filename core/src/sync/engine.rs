//! The sync engine (`docs/orttaai-link.md` §6, §9): one thread sends local
//! changes a moment after they happen, another holds a request open on the
//! Mac so its changes arrive within moments. When the Mac can't be reached,
//! changes wait in the outbox and go on the next connection.

use super::client::{ClientError, LinkClient};
use super::discovery::{discover_target_on_port, DiscoveredMac, UDP_DISCOVERY_PORT};
use super::model::{DeviceKind, Envelope, RecordKind};
use super::store::{now_ms, ApplyResult, DeviceInfo, LinkedMac, SyncCounts};
use super::wire::*;
use crate::store::Store;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Minimum time between automatic background LAN rediscovery scans when the Mac
/// is unreachable. Manual "Sync Now" bypasses this cooldown immediately.
const REDISCOVERY_COOLDOWN: Duration = Duration::from_secs(15);
/// Maximum time spent looking for a linked Mac's updated LAN IP or port.
const REDISCOVERY_WAIT: Duration = Duration::from_secs(3);
/// Maximum remembered LAN hosts per linked Mac (freshly discovered ones first).
const MAX_STORED_HOSTS: usize = 8;

/// What the Devices page shows.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkStatus {
    pub linked: bool,
    pub mac_name: Option<String>,
    /// `idle` (up to date), `syncing`, `offline`, `unlinked`, `updateMac`, `error`.
    pub state: String,
    pub message: Option<String>,
    /// The last time the Mac answered, in ms.
    pub last_sync_ms: Option<i64>,
    pub via_tailscale: bool,
    pub host: Option<String>,
    pub counts: SyncCounts,
    pub icloud: Option<ICloudStatus>,
    pub device_id: Option<String>,
    pub tailscale_name: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum LinkError {
    #[error("{0}")]
    Client(#[from] ClientError),
    #[error("{0}")]
    Store(#[from] crate::error::CoreError),
    #[error("that link isn't from Orttaai on a Mac")]
    BadInvite,
}

/// Links this PC to a Mac with the 6-digit code shown there.
pub fn link_with_code(
    store: &Store,
    mac: &DiscoveredMac,
    code: &str,
    device: &DeviceInfo,
) -> Result<LinkedMac, LinkError> {
    let invite = LinkInvite {
        mac_device_id: mac.mac_device_id.clone(),
        name: mac.name.clone(),
        hosts: mac.hosts.clone(),
        port: mac.port,
        fingerprint: mac.fingerprint.clone(),
        tailscale_name: None,
        secret: String::new(),
    };
    link(
        store,
        &invite,
        None,
        Some(code.chars().filter(char::is_ascii_digit).collect()),
        device,
    )
}

/// Links this PC with the link copied on the Mac (works away from home).
pub fn link_with_invite(
    store: &Store,
    text: &str,
    device: &DeviceInfo,
) -> Result<LinkedMac, LinkError> {
    let invite = LinkInvite::parse(text).ok_or(LinkError::BadInvite)?;
    let secret = invite.secret.clone();
    link(store, &invite, Some(secret), None, device)
}

fn link(
    store: &Store,
    invite: &LinkInvite,
    secret: Option<String>,
    code: Option<String>,
    device: &DeviceInfo,
) -> Result<LinkedMac, LinkError> {
    let device_id = store.sync_device_id()?;
    let client = LinkClient::new(&invite.fingerprint, None, &device.app_version);
    let ask = PairRequest {
        secret,
        code,
        device: LinkDeviceInfo {
            device_id,
            kind: DeviceKind::this_platform(),
            name: device.name.clone(),
            model: device.model.clone(),
            app: "Orttaai".into(),
            app_version: Some(device.app_version.clone()),
            os_version: Some(device.os_version.clone()),
        },
    };
    let mut hosts = invite.hosts.clone();
    if let Some(ts) = &invite.tailscale_name {
        hosts.push(ts.clone());
    }
    let mut last_error = None;
    for host in &hosts {
        match client.post::<_, PairResponse>(
            host,
            invite.port,
            "/link/v1/pair",
            &ask,
            Duration::from_secs(10),
        ) {
            Ok(answer) => {
                let mac = LinkedMac {
                    mac_device_id: answer.mac_device_id,
                    name: answer.name,
                    fingerprint: invite.fingerprint.clone(),
                    token: answer.token,
                    hosts: invite.hosts.clone(),
                    port: invite.port,
                    tailscale_name: answer
                        .tailscale_name
                        .or_else(|| invite.tailscale_name.clone()),
                    last_host: Some(host.clone()),
                };
                store.sync_link(&mac, device)?;
                return Ok(mac);
            }
            Err(e) if e.is_unreachable() => last_error = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last_error
        .unwrap_or_else(|| ClientError::Unreachable("the Mac".into(), "no address to try".into()))
        .into())
}

#[derive(Default)]
struct WakeState {
    send_nudged: bool,
    receive_nudged: bool,
    send_force_rediscover: bool,
    receive_force_rediscover: bool,
    /// Bumped on explicit "Sync Now" so both loops exit backoff immediately.
    sync_now_seq: u64,
    /// Bumped on link and unlink so loops pick up the new Mac.
    generation: u64,
}

struct Shared {
    status: Mutex<LinkStatus>,
    wake: Condvar,
    wake_state: Mutex<WakeState>,
    stop: AtomicBool,
    /// True while the engine last saw the Mac as unreachable, so whichever loop
    /// reconnects first wakes the other out of backoff immediately.
    offline: AtomicBool,
    /// Serializes automatic rediscovery across send/receive loops.
    last_rediscovery: Mutex<Option<Instant>>,
    udp_discovery_port: u16,
    use_mdns: bool,
}

/// Runs sync in the background while this PC is linked.
#[derive(Clone)]
pub struct LinkEngine {
    db_path: PathBuf,
    device: DeviceInfo,
    shared: Arc<Shared>,
    on_change: Arc<dyn Fn(&ApplyResult) + Send + Sync>,
    on_status: Arc<dyn Fn(&LinkStatus) + Send + Sync>,
}

impl LinkEngine {
    /// `on_change` runs after records from the Mac changed something here;
    /// `on_status` whenever the status changes.
    pub fn start(
        db_path: PathBuf,
        device: DeviceInfo,
        on_change: impl Fn(&ApplyResult) + Send + Sync + 'static,
        on_status: impl Fn(&LinkStatus) + Send + Sync + 'static,
    ) -> Self {
        Self::start_with_discovery(
            db_path,
            device,
            UDP_DISCOVERY_PORT,
            true,
            on_change,
            on_status,
        )
    }

    /// Test seam: starts the sync engine with a custom UDP discovery port (and
    /// optional mDNS toggle) so integration tests can verify automatic port/IP
    /// recovery without touching system ports.
    pub fn start_with_discovery(
        db_path: PathBuf,
        device: DeviceInfo,
        udp_discovery_port: u16,
        use_mdns: bool,
        on_change: impl Fn(&ApplyResult) + Send + Sync + 'static,
        on_status: impl Fn(&LinkStatus) + Send + Sync + 'static,
    ) -> Self {
        let engine = Self {
            db_path,
            device,
            shared: Arc::new(Shared {
                status: Mutex::new(LinkStatus {
                    state: "idle".into(),
                    ..Default::default()
                }),
                wake: Condvar::new(),
                wake_state: Mutex::new(WakeState::default()),
                stop: AtomicBool::new(false),
                offline: AtomicBool::new(false),
                last_rediscovery: Mutex::new(None),
                udp_discovery_port,
                use_mdns,
            }),
            on_change: Arc::new(on_change),
            on_status: Arc::new(on_status),
        };
        let sender = engine.clone();
        std::thread::Builder::new()
            .name("orttaai-link-send".into())
            .spawn(move || sender.send_loop())
            .ok();
        let receiver = engine.clone();
        std::thread::Builder::new()
            .name("orttaai-link-receive".into())
            .spawn(move || receiver.receive_loop())
            .ok();
        engine.refresh_status();
        engine
    }

    pub fn status(&self) -> LinkStatus {
        self.shared
            .status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Something changed locally: wake the sender promptly.
    pub fn nudge(&self) {
        if let Ok(mut st) = self.shared.wake_state.lock() {
            st.send_nudged = true;
        }
        self.shared.wake.notify_all();
    }

    /// The user asked to sync now: wake BOTH push and pull loops immediately out
    /// of any backoff, bypass rediscovery cooldown, and refresh the connection
    /// even when no local changes are waiting.
    pub fn sync_now(&self) {
        if let Ok(mut last) = self.shared.last_rediscovery.lock() {
            *last = None;
        }
        if let Ok(mut st) = self.shared.wake_state.lock() {
            st.send_nudged = true;
            st.receive_nudged = true;
            st.send_force_rediscover = true;
            st.receive_force_rediscover = true;
            st.sync_now_seq += 1;
        }
        self.update(|s| {
            if s.linked && matches!(s.state.as_str(), "offline" | "error") {
                s.state = "syncing".into();
                s.message = None;
            }
        });
        self.shared.wake.notify_all();
    }

    /// The link changed (linked or unlinked): start over with it.
    pub fn relinked(&self) {
        if let Ok(mut last) = self.shared.last_rediscovery.lock() {
            *last = None;
        }
        if let Ok(mut st) = self.shared.wake_state.lock() {
            st.generation += 1;
            st.send_nudged = true;
            st.receive_nudged = true;
        }
        self.refresh_status();
        self.shared.wake.notify_all();
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.wake.notify_all();
    }

    fn wake_other_after_recovery(&self, is_send: bool) {
        if let Ok(mut st) = self.shared.wake_state.lock() {
            if is_send {
                st.receive_nudged = true;
            } else {
                st.send_nudged = true;
            }
        }
        self.shared.wake.notify_all();
    }

    fn wake_counters(&self) -> (u64, u64) {
        self.shared
            .wake_state
            .lock()
            .map(|st| (st.generation, st.sync_now_seq))
            .unwrap_or((0, 0))
    }

    fn take_send_force(&self) -> bool {
        self.shared
            .wake_state
            .lock()
            .map(|mut st| std::mem::take(&mut st.send_force_rediscover))
            .unwrap_or(false)
    }

    fn take_receive_force(&self) -> bool {
        self.shared
            .wake_state
            .lock()
            .map(|mut st| std::mem::take(&mut st.receive_force_rediscover))
            .unwrap_or(false)
    }

    fn open(&self) -> Option<Store> {
        Store::open(&self.db_path).ok()
    }

    fn update(&self, change: impl FnOnce(&mut LinkStatus)) {
        let snapshot = {
            let Ok(mut status) = self.shared.status.lock() else {
                return;
            };
            let before = status.clone();
            change(&mut status);
            if *status == before {
                return;
            }
            status.clone()
        };
        (self.on_status)(&snapshot);
    }

    /// Rereads the link and counts from the database.
    pub fn refresh_status(&self) {
        let Some(store) = self.open() else { return };
        let mac = store.sync_linked_mac().ok().flatten();
        let counts = store.sync_counts().unwrap_or_default();
        let device_id = store.sync_get("device_id").ok().flatten();
        self.update(|s| {
            s.linked = mac.is_some();
            s.mac_name = mac.as_ref().map(|m| m.name.clone());
            s.tailscale_name = mac.as_ref().and_then(|m| m.tailscale_name.clone());
            s.counts = counts;
            s.device_id = device_id;
            if mac.is_none() {
                s.state = "idle".into();
                s.message = None;
                s.host = None;
                s.icloud = None;
            }
        });
    }

    /// Waits up to `timeout` for a send nudge, sync-now, relink, or stop.
    fn sleep_send(&self, timeout: Duration, seen_gen: u64, seen_sync: u64) {
        let Ok(st) = self.shared.wake_state.lock() else {
            return;
        };
        let (mut st, _) = self
            .shared
            .wake
            .wait_timeout_while(st, timeout, |s| {
                !s.send_nudged
                    && s.generation == seen_gen
                    && s.sync_now_seq == seen_sync
                    && !self.shared.stop.load(Ordering::SeqCst)
            })
            .unwrap_or_else(|e| e.into_inner());
        st.send_nudged = false;
    }

    /// Waits up to `timeout` for a receive wake, sync-now, relink, or stop.
    fn sleep_receive(&self, timeout: Duration, seen_gen: u64, seen_sync: u64) {
        let Ok(st) = self.shared.wake_state.lock() else {
            return;
        };
        let (mut st, _) = self
            .shared
            .wake
            .wait_timeout_while(st, timeout, |s| {
                !s.receive_nudged
                    && s.generation == seen_gen
                    && s.sync_now_seq == seen_sync
                    && !self.shared.stop.load(Ordering::SeqCst)
            })
            .unwrap_or_else(|e| e.into_inner());
        st.receive_nudged = false;
    }

    fn stopped(&self) -> bool {
        self.shared.stop.load(Ordering::SeqCst)
    }

    /// The addresses to try, best first.
    fn hosts(mac: &LinkedMac) -> Vec<String> {
        let mut hosts = Vec::new();
        if let Some(last) = &mac.last_host {
            hosts.push(last.clone());
        }
        for h in mac.hosts.iter().chain(mac.tailscale_name.iter()) {
            if !hosts.contains(h) {
                hosts.push(h.clone());
            }
        }
        hosts
    }

    /// Merges newly discovered LAN hosts ahead of previously known ones,
    /// keeping `.local` and existing fallbacks within [`MAX_STORED_HOSTS`].
    fn merge_discovered_hosts(discovered: &[String], existing: &[String]) -> Vec<String> {
        let mut merged = Vec::new();
        for h in discovered.iter().chain(existing.iter()) {
            if !h.is_empty() && !merged.contains(h) {
                merged.push(h.clone());
                if merged.len() >= MAX_STORED_HOSTS {
                    break;
                }
            }
        }
        merged
    }

    /// Runs `call` against the first address that answers, remembering it.
    /// If all cached addresses are unreachable, automatically rediscovers the
    /// linked Mac on the LAN (verified by BOTH `mac_device_id` and pinned
    /// public-key `fingerprint`) so a Mac restart onto a new port or a Wi-Fi
    /// DHCP IP change heals itself without unlinking.
    fn with_mac<T>(
        &self,
        store: &Store,
        mac: &mut LinkedMac,
        force_rediscover: bool,
        is_send: bool,
        call: impl Fn(&LinkClient, &str, u16) -> Result<T, ClientError>,
    ) -> Result<T, ClientError> {
        let client = LinkClient::new(
            &mac.fingerprint,
            Some(mac.token.clone()),
            &self.device.app_version,
        );
        let record_success =
            |mac: &mut LinkedMac, host: &str, port: u16, new_hosts: Option<Vec<String>>| {
                let mut changed = false;
                if let Some(hosts) = new_hosts {
                    if mac.hosts != hosts {
                        mac.hosts = hosts;
                        changed = true;
                    }
                }
                if mac.port != port {
                    mac.port = port;
                    changed = true;
                }
                if mac.last_host.as_deref() != Some(host) {
                    mac.last_host = Some(host.to_string());
                    changed = true;
                }
                if changed {
                    let _ = store.sync_save_linked_mac(mac);
                }
                let via_tailscale =
                    mac.tailscale_name.as_deref() == Some(host) || host.starts_with("100.");
                self.update(|s| {
                    s.host = Some(host.to_string());
                    s.via_tailscale = via_tailscale;
                    s.last_sync_ms = Some(now_ms());
                });
                let was_offline = self.shared.offline.swap(false, Ordering::SeqCst);
                if changed || was_offline {
                    self.wake_other_after_recovery(is_send);
                }
            };

        let initial_hosts = Self::hosts(mac);
        let initial_port = mac.port;
        let mut last = None;
        for host in &initial_hosts {
            match call(&client, host, initial_port) {
                Ok(value) => {
                    record_success(mac, host, initial_port, None);
                    return Ok(value);
                }
                Err(e) if e.is_unreachable() || matches!(e, ClientError::WrongKey(_)) => {
                    last = Some(e);
                }
                Err(e) => return Err(e),
            }
        }

        // Check if the other loop (send vs receive) just saved a fresh endpoint.
        if let Ok(Some(fresh)) = store.sync_linked_mac() {
            if fresh.mac_device_id == mac.mac_device_id
                && fresh.fingerprint == mac.fingerprint
                && (fresh.port != initial_port
                    || fresh.hosts != mac.hosts
                    || fresh.last_host != mac.last_host)
            {
                let fresh_hosts = Self::hosts(&fresh);
                for host in &fresh_hosts {
                    if fresh.port == initial_port && initial_hosts.contains(host) {
                        continue;
                    }
                    match call(&client, host, fresh.port) {
                        Ok(value) => {
                            *mac = fresh;
                            record_success(mac, host, mac.port, None);
                            return Ok(value);
                        }
                        Err(e) if e.is_unreachable() || matches!(e, ClientError::WrongKey(_)) => {
                            last = Some(e);
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }

        // Rediscover the Mac on the local network (UDP broadcast + unicast hint
        // probes + Bonjour), strictly matching both device id and pinned key.
        if let Some(found) = self.rediscover_mac(mac, force_rediscover) {
            let merged_hosts = Self::merge_discovered_hosts(&found.hosts, &mac.hosts);
            let mut try_hosts = found.hosts.clone();
            for h in &merged_hosts {
                if !try_hosts.contains(h) {
                    try_hosts.push(h.clone());
                }
            }
            for host in &try_hosts {
                if found.port == initial_port && initial_hosts.contains(host) {
                    continue;
                }
                match call(&client, host, found.port) {
                    Ok(value) => {
                        tracing::info!(
                            "reconnected to linked Mac via rediscovery at {host}:{}",
                            found.port
                        );
                        record_success(mac, host, found.port, Some(merged_hosts));
                        return Ok(value);
                    }
                    Err(e) if e.is_unreachable() || matches!(e, ClientError::WrongKey(_)) => {
                        last = Some(e);
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        // Speculative fallback for older Macs or after a Mac returns to DEFAULT_PORT (47821).
        // Ignore WrongKey here: another Mac or service on 47821 is not our linked Mac and
        // should not turn an unreachable state into a terminal WrongKey error.
        if initial_port != DEFAULT_PORT {
            for host in &initial_hosts {
                match call(&client, host, DEFAULT_PORT) {
                    Ok(value) => {
                        record_success(mac, host, DEFAULT_PORT, None);
                        return Ok(value);
                    }
                    Err(ClientError::WrongKey(_)) => {}
                    Err(e) if e.is_unreachable() => {
                        if last.is_none() {
                            last = Some(e);
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        }

        Err(last.unwrap_or_else(|| ClientError::Unreachable("the Mac".into(), "no address".into())))
    }

    fn rediscover_mac(&self, mac: &LinkedMac, force: bool) -> Option<DiscoveredMac> {
        {
            let Ok(mut last) = self.shared.last_rediscovery.lock() else {
                return None;
            };
            if !force && last.is_some_and(|t| t.elapsed() < REDISCOVERY_COOLDOWN) {
                return None;
            }
            *last = Some(Instant::now());
        }
        let hints = Self::hosts(mac);
        discover_target_on_port(
            self.shared.udp_discovery_port,
            REDISCOVERY_WAIT,
            &mac.mac_device_id,
            &mac.fingerprint,
            &hints,
            self.shared.use_mdns,
        )
    }

    fn note_error(&self, error: &ClientError) {
        if matches!(error, ClientError::Unreachable(..)) {
            self.shared.offline.store(true, Ordering::SeqCst);
        }
        let (state, message) = match error {
            ClientError::Unreachable(..) => (
                "offline",
                "Can't reach the Mac right now. Changes wait here and sync when it's back."
                    .to_string(),
            ),
            ClientError::Unlinked => (
                "unlinked",
                "This PC was removed on the Mac. Link it again to keep syncing.".to_string(),
            ),
            ClientError::UpdateMac => (
                "updateMac",
                "Update Orttaai on the Mac to keep syncing. Changes wait here.".to_string(),
            ),
            ClientError::WrongKey(_) => ("error", error.to_string()),
            _ => ("error", error.to_string()),
        };
        self.update(|s| {
            s.state = state.into();
            s.message = Some(message);
        });
    }

    fn note_ok(&self, store: &Store) {
        let counts = store.sync_counts().unwrap_or_default();
        self.update(|s| {
            s.state = if counts.waiting > 0 {
                "syncing".into()
            } else {
                "idle".into()
            };
            s.message = None;
            s.counts = counts;
        });
    }

    // ---- Sending ---------------------------------------------------------------

    fn send_loop(&self) {
        let mut backoff = 0usize;
        let mut last_device_check = Instant::now() - Duration::from_secs(3600);
        let mut last_sync_seq = 0u64;
        while !self.stopped() {
            let (generation, sync_seq) = self.wake_counters();
            if sync_seq != last_sync_seq {
                last_sync_seq = sync_seq;
                backoff = 0;
            }
            let force_rediscover = self.take_send_force();
            let pause = match self.send_once(&mut last_device_check, force_rediscover) {
                Ok(true) => Duration::from_millis(50),
                Ok(false) => {
                    backoff = 0;
                    Duration::from_secs(2)
                }
                Err(e) => {
                    self.note_error(&e);
                    if matches!(e, ClientError::Unlinked) {
                        Duration::from_secs(300)
                    } else {
                        backoff = (backoff + 1).min(4);
                        Duration::from_secs([5, 15, 60, 300][backoff - 1])
                    }
                }
            };
            self.sleep_send(pause, generation, sync_seq);
        }
    }

    /// Sends one batch. `Ok(true)` when more are waiting.
    fn send_once(
        &self,
        last_device_check: &mut Instant,
        force_rediscover: bool,
    ) -> Result<bool, ClientError> {
        let Some(store) = self.open() else {
            return Ok(false);
        };
        let Some(mut mac) = store.sync_linked_mac().ok().flatten() else {
            return Ok(false);
        };
        let _ = store.sync_collect();
        if last_device_check.elapsed() > Duration::from_secs(60) {
            *last_device_check = Instant::now();
            let _ = store.sync_publish_device(&self.device);
        }
        let batch = store.sync_outgoing(MAXIMUM_BATCH).unwrap_or_default();
        if batch.is_empty() {
            let counts = store.sync_counts().unwrap_or_default();
            self.update(|s| s.counts = counts);
            return Ok(false);
        }
        self.update(|s| s.state = "syncing".into());
        let request = PushRequest {
            records: batch.iter().map(LinkRecord::from).collect(),
        };
        let answer: PushResponse = self.with_mac(
            &store,
            &mut mac,
            force_rediscover,
            true,
            |client, host, port| {
                client.post(
                    host,
                    port,
                    "/sync/v1/push",
                    &request,
                    Duration::from_secs(60),
                )
            },
        )?;
        for accepted in &answer.accepted {
            let _ = store.sync_acknowledge(&accepted.record_name, &accepted.revision.revision());
        }
        for rejected in &answer.rejected {
            let _ = store.sync_mark_failed(&rejected.record_name, &rejected.problem);
        }
        if !answer.newer.is_empty() {
            let newer: Vec<Envelope> = answer
                .newer
                .iter()
                .filter_map(|r| r.envelope().ok())
                .collect();
            if let Ok(result) = store.sync_apply(&newer) {
                if result.changed > 0 {
                    (self.on_change)(&result);
                }
            }
        }
        self.note_ok(&store);
        Ok(batch.len() >= MAXIMUM_BATCH)
    }

    // ---- Receiving -------------------------------------------------------------

    fn receive_loop(&self) {
        let mut backoff = 0usize;
        let mut last_status = Instant::now() - Duration::from_secs(3600);
        let mut last_sync_seq = 0u64;
        while !self.stopped() {
            let (generation, sync_seq) = self.wake_counters();
            if sync_seq != last_sync_seq {
                last_sync_seq = sync_seq;
                backoff = 0;
            }
            let force_now = self.take_receive_force();
            let was_offline =
                self.shared.offline.load(Ordering::SeqCst) || self.status().state == "offline";
            match self.receive_once(&mut last_status, force_now, was_offline) {
                Ok(()) => backoff = 0,
                Err(e) => {
                    self.note_error(&e);
                    backoff = (backoff + 1).min(4);
                    let pause = if matches!(e, ClientError::Unlinked) {
                        300
                    } else {
                        [5, 15, 60, 300][backoff - 1]
                    };
                    self.sleep_receive(Duration::from_secs(pause), generation, sync_seq);
                }
            }
            if !self.status().linked {
                // Not linked: check again shortly (linking bumps the generation).
                self.sleep_receive(Duration::from_secs(5), generation, sync_seq);
            }
        }
    }

    fn receive_once(
        &self,
        last_status: &mut Instant,
        force_now: bool,
        was_offline: bool,
    ) -> Result<(), ClientError> {
        let Some(store) = self.open() else {
            std::thread::sleep(Duration::from_secs(2));
            return Ok(());
        };
        let Some(mut mac) = store.sync_linked_mac().ok().flatten() else {
            return Ok(());
        };
        if force_now || was_offline || last_status.elapsed() > Duration::from_secs(60) {
            let status: StatusResponse =
                self.with_mac(&store, &mut mac, force_now, false, |client, host, port| {
                    client.get(host, port, "/link/v1/status", Duration::from_secs(10))
                })?;
            *last_status = Instant::now();
            if status.tailscale_name != mac.tailscale_name && status.tailscale_name.is_some() {
                mac.tailscale_name = status.tailscale_name.clone();
                let _ = store.sync_save_linked_mac(&mac);
            }
            self.update(|s| {
                s.icloud = Some(status.icloud.clone());
                s.mac_name = Some(status.name.clone());
                s.tailscale_name = mac.tailscale_name.clone();
            });
            // Clear "Waiting for the Mac" / "Syncing" immediately once the Mac
            // answered instead of waiting out a 25 s long-poll.
            self.note_ok(&store);
        }
        let mut quick_catchup = force_now || was_offline;
        loop {
            let cursor = store.sync_cursor().unwrap_or_default();
            let wait_secs = if quick_catchup { 0 } else { 25 };
            let path =
                format!("/sync/v1/changes?since={cursor}&limit={MAXIMUM_BATCH}&wait={wait_secs}");
            let page: ChangesResponse =
                self.with_mac(&store, &mut mac, force_now, false, |client, host, port| {
                    client.get(host, port, &path, Duration::from_secs(40))
                })?;
            let envelopes: Vec<Envelope> = page
                .records
                .iter()
                .filter_map(|r| r.envelope().ok())
                .collect();
            if !envelopes.is_empty() {
                if let Ok(result) = store.sync_apply(&envelopes) {
                    if result.changed > 0 {
                        (self.on_change)(&result);
                    }
                }
            }
            let _ = store.sync_set_cursor(&page.cursor);
            self.note_ok(&store);
            if !page.more || self.stopped() {
                return Ok(());
            }
            quick_catchup = true;
        }
    }
}

/// Whether a change touched what the History and Home screens show.
pub fn touches_history(result: &ApplyResult) -> bool {
    result.kinds.contains(&RecordKind::Dictation)
}
