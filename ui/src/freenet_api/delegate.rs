//! Delegate integration for signing and key persistence.
//!
//! All signing goes through the delegate. The UI sends content to sign,
//! the delegate signs with its stored key and returns the signed object.
//! The response handler then sends the signed data to the network.

#[allow(unused_imports)]
use ciborium::{de::from_reader, ser::into_writer};
use delta_core::{DelegateResponse, PageId};
use delta_delegate_protocol::{SiteReply, SiteRequest};
use delta_site_v2::{PageBody, UnsignedPage};
use dioxus::prelude::*;
#[allow(unused_imports)]
use freenet_stdlib::client_api::ClientRequest;
#[allow(unused_imports)]
use freenet_stdlib::client_api::DelegateRequest as StdlibDelegateRequest;
use freenet_stdlib::prelude::*;
use std::collections::BTreeMap;

use super::delegate_migration::correlation::ERR_KNOWN_SITES_DECODE_PREFIX;
use super::delegate_migration::PredecessorCapabilities;
use crate::state;

/// Site delegate WASM.
const SITE_DELEGATE_WASM: &[u8] = include_bytes!("../../public/contracts/site_delegate.wasm");

// Legacy delegate keys for migration (auto-generated from legacy_delegates.toml).
include!(concat!(env!("OUT_DIR"), "/legacy_delegates.rs"));

/// Pending signed pages waiting to be sent to the network.
pub static PENDING_UPDATES: GlobalSignal<BTreeMap<(String, PageId), ContractKey>> =
    GlobalSignal::new(BTreeMap::new);

/// Pending config update waiting for delegate signature.
static PENDING_CONFIG: GlobalSignal<Option<ContractKey>> = GlobalSignal::new(|| None);

/// Prefixes for which the CURRENT delegate is confirmed to hold a signing key.
/// Signing ALWAYS routes to the current delegate (see `signing_target`); this
/// tracks whether the key is confirmed there yet, purely for diagnostics (a
/// sign before it is confirmed may fail transiently until the per-prefix key
/// export migration completes).
static CURRENT_KEY_PREFIXES: GlobalSignal<Vec<String>> = GlobalSignal::new(Vec::new);

/// Whether the current delegate has ANY signing key (legacy single-key format).
static HAS_CURRENT_LEGACY_KEY: GlobalSignal<bool> = GlobalSignal::new(|| false);

/// Whether the current delegate's KnownSites has been loaded (and was non-empty).
/// When true, legacy KnownSites are ignored to respect site removals.
static CURRENT_SITES_LOADED: GlobalSignal<bool> = GlobalSignal::new(|| false);

/// Prefixes for which we've received PublicKey from any delegate (legacy or current).
/// Used to resolve race: PublicKey may arrive before KnownSites creates the site entry.
static OWNER_PREFIXES: GlobalSignal<Vec<String>> = GlobalSignal::new(Vec::new);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SweepPhase {
    /// Ready to start a sweep (initial state, or previous round was interrupted
    /// by a disconnect).
    Idle,
    /// A sweep was dispatched in `round` and has not yet completed cleanly.
    InFlight {
        round: u64,
        /// Set if any dispatch send failed during this round. A round with a
        /// send failure cannot seal as `Completed`.
        send_failed: bool,
    },
    /// A sweep ran to completion with confirmed node liveness and no send
    /// failures. Later reconnects in this page load will not re-run it.
    Completed,
}

/// Host-testable lifecycle tracker for a per-page-load legacy migration sweep.
///
/// Uses a plain `Mutex` (like `DISCOVERY_GENERATION`'s atomic) so native unit
/// tests can drive begin / complete / disconnect transitions directly without
/// a Dioxus runtime. Interrupted sweeps stay eligible for retry on reconnect
/// (throttled by `connection::RECONNECT_BACKOFF`, which does not reset until a
/// connection survives its stability window) rather than hitting a silent
/// permanent cap that could strand a returning user.
struct SweepLifecycle {
    phase: std::sync::Mutex<SweepPhase>,
}

impl SweepLifecycle {
    const fn new() -> Self {
        Self {
            phase: std::sync::Mutex::new(SweepPhase::Idle),
        }
    }

    /// Claim the right to dispatch a sweep for `round`.
    ///
    /// Returns `true` only when `Idle`. Calling this again while `InFlight` or
    /// `Completed` returns `false`.
    fn try_begin(&self, round: u64) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        match *phase {
            SweepPhase::Idle => {
                *phase = SweepPhase::InFlight {
                    round,
                    send_failed: false,
                };
                true
            }
            SweepPhase::InFlight { .. } | SweepPhase::Completed => false,
        }
    }

    /// Record that a WebSocket send failed during `round`, preventing that
    /// round from sealing as `Completed`.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn record_send_failure(&self, round: u64) {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        if let SweepPhase::InFlight {
            round: active,
            send_failed,
        } = &mut *phase
        {
            if *active == round {
                *send_failed = true;
            }
        }
    }

    /// Whether `round` is currently `InFlight` with a recorded send failure.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn has_send_failure(&self, round: u64) -> bool {
        let phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        matches!(
            *phase,
            SweepPhase::InFlight {
                round: active,
                send_failed: true,
            } if active == round
        )
    }

    /// Mark `round` completed if it is still the active `InFlight` round and
    /// suffered no send failures. Returns `true` iff the phase transitioned to
    /// `Completed`.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    fn mark_completed(&self, round: u64) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        match *phase {
            SweepPhase::InFlight {
                round: active,
                send_failed: false,
            } if active == round => {
                *phase = SweepPhase::Completed;
                true
            }
            _ => false,
        }
    }

    /// Handle a WebSocket disconnect.
    ///
    /// Only an `InFlight` sweep is interrupted and reset to `Idle` for retry
    /// (returning `true`). A `Completed` sweep stays `Completed` so reconnects
    /// do not re-dispatch the legacy request train (freenet/delta#57).
    fn on_disconnect(&self) -> bool {
        let mut phase = self.phase.lock().unwrap_or_else(|e| e.into_inner());
        match *phase {
            SweepPhase::InFlight { .. } => {
                *phase = SweepPhase::Idle;
                true
            }
            SweepPhase::Idle | SweepPhase::Completed => false,
        }
    }

    #[cfg(test)]
    fn phase(&self) -> SweepPhase {
        *self.phase.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Lifecycle of the hand-rolled legacy sweep ([`fire_legacy_migration`]).
///
/// Deferring legacy queries until the current delegate's `KnownSites` response
/// arrives guarantees that a legacy response cannot race ahead of the current
/// one and resurrect deleted sites. Once the sweep survives its completion
/// window (`LEGACY_SWEEP_COMPLETION_MS`) with no send failures AND a live
/// current-delegate reply confirms the socket is not half-open, it transitions
/// to `Completed` and reconnects in this page load will not re-run it
/// (freenet/delta#57). A disconnect while `InFlight` resets it so the reconnect
/// re-probes (#53).
///
/// Note it stays `Idle` forever when `LEGACY_DELEGATES` is empty, because
/// `fire_legacy_migration` returns before latching.
static LEGACY_SWEEP: SweepLifecycle = SweepLifecycle::new();

/// Lifecycle of the `freenet-migrate` secret carry-forward
/// ([`start_delegate_secret_migration`]).
///
/// This latch is load-bearing, not tidiness. `start_delegate_secret_migration`
/// is called from the current delegate's `KnownSites` arm, and the migration's
/// own read-merge-write sends `GetKnownSites` to that same delegate — whose
/// reply falls through into that arm (deliberately, so the shipped sweep still
/// sees it). Without a latch that is a self-retrigger loop: each run spawns
/// another run, one per data-bearing predecessor.
///
/// Once the async walk finishes cleanly (`report_may_seal_page_load`) with a
/// live post-walk current-delegate ping it transitions to `Completed` so later
/// reconnects do not re-run it; a disconnect mid-walk aborts pending transport
/// slots and resets it so the reconnect retries cleanly.
static SECRET_MIGRATION: SweepLifecycle = SweepLifecycle::new();

/// Monotonic count of valid responses received from the CURRENT delegate.
/// Used by the legacy-sweep completion check to prove the socket and node are
/// still alive before sealing `LEGACY_SWEEP` as `Completed` (preventing a
/// half-open TCP drop or suspended browser tab from sealing on wall-clock time
/// alone).
static CURRENT_DELEGATE_REPLY_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn current_delegate_reply_seq() -> u64 {
    CURRENT_DELEGATE_REPLY_SEQ.load(std::sync::atomic::Ordering::SeqCst)
}

fn note_current_delegate_reply() {
    CURRENT_DELEGATE_REPLY_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Bitmask of legacy delegate generation indices (bit `g` for `g < 64`) that
/// actually answered at least one request in this page load. Passed into
/// `delegate_migration::report_may_seal_page_load` so a generation proved
/// installed on this node cannot silently seal `SECRET_MIGRATION` if its
/// `probe_executable` timed out under congestion.
static OBSERVED_LEGACY_GENERATIONS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn note_observed_legacy_generation(generation: usize) {
    if let Some(bit) = 1u64.checked_shl(generation as u32) {
        OBSERVED_LEGACY_GENERATIONS.fetch_or(bit, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn observed_legacy_generations_mask() -> u64 {
    OBSERVED_LEGACY_GENERATIONS.load(std::sync::atomic::Ordering::SeqCst)
}

/// Monotonic round id for `start_delegate_secret_migration`, incremented when
/// a disconnect interrupts an in-flight secret-migration walk so `WasmChannel`
/// aborts the stale task immediately instead of colliding in `REGISTRY`.
static SECRET_MIGRATION_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn current_secret_migration_generation() -> u64 {
    SECRET_MIGRATION_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

fn begin_new_secret_migration_generation() {
    SECRET_MIGRATION_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Whether `generation` is still the active secret-migration round. Used by
/// `delegate_migration::wasm_transport::WasmChannel` to fail fast when a
/// disconnect interrupted the walk.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub(crate) fn secret_migration_generation_is_current(generation: u64) -> bool {
    generation == current_secret_migration_generation()
}

/// Whether the CURRENT delegate's `KnownSites` reply has arrived.
///
/// Distinct from [`CURRENT_SITES_LOADED`], which means "the current delegate
/// answered AND held state" and can also be set by a legacy contribution. This
/// one is purely "did the current delegate answer yet", which is what tells the
/// UI whether an empty site list means "none" or "not found yet" (#52).
static CURRENT_KNOWN_SITES_ANSWERED: GlobalSignal<bool> = GlobalSignal::new(|| false);

/// Whether a [`save_known_sites`] is waiting for the current delegate's list.
/// It stays set when the read gets no answer, so the reconnect's own load
/// finishes the save.
static KNOWN_SITES_SAVE_PENDING: GlobalSignal<bool> = GlobalSignal::new(|| false);

/// How many times [`save_known_sites`] has been called in this page load.
/// See [`resave_known_sites_if_saved_since`].
static KNOWN_SITES_SAVES: GlobalSignal<u64> = GlobalSignal::new(|| 0);

// Tombstones let us persist removed prefixes across refreshes WITHOUT
// changing the delegate WASM schema — the delegate just stores/returns
// the Vec<KnownSiteRecord> as-is; the UI interprets sentinel entries via
// KnownSiteRecord::is_tombstone / KnownSiteRecord::tombstone in delta_core.

/// Register the site delegate with the Freenet node.
pub fn register_delegate() {
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async {
            let delegate_code = DelegateCode::from(SITE_DELEGATE_WASM.to_vec());
            let params = Parameters::from(Vec::<u8>::new());
            let delegate = Delegate::from((&delegate_code, &params));
            let container = DelegateContainer::Wasm(DelegateWasmAPIVersion::V1(delegate));

            // stdlib 0.8 removed the world-known `DEFAULT_CIPHER` / `DEFAULT_NONCE`
            // constants; supply a per-install random cipher/nonce instead. See
            // `site_delegate_cipher_material` for the full rationale.
            let (cipher, nonce) = site_delegate_cipher_material();
            let request = ClientRequest::DelegateOp(StdlibDelegateRequest::RegisterDelegate {
                delegate: container,
                cipher,
                nonce,
            });

            let mut api = super::connection::WEB_API.write();
            if let Some(web_api) = api.as_mut() {
                match web_api.send(request).await {
                    Ok(_) => {
                        // `delegate_registered` goes on when the node answers.
                        log("Delta: delegate registration sent");
                    }
                    Err(e) => log(&format!("Delta: delegate registration failed: {e:?}")),
                }
            }
        });
    }
}

/// The node has registered the current delegate, so it can be asked things.
///
/// The node works on requests side by side. A request sent right behind the
/// registration can overtake it and fail with "missing delegate", and then
/// this page load would show no sites. That is most likely on the first visit
/// after a new delegate is published, the visit that brings the owner's keys
/// over from the old one.
fn delegate_registered() {
    log("Delta: delegate registered");
    // The legacy sweep waits longer still, for the current delegate's list (see
    // the KnownSites arm of `handle_delegate_response`): an old delegate that
    // answered first could bring back sites the user removed. Sending the sweep
    // from here was measured for #52 and saves only about 50 ms.
    request_public_key();
    load_known_sites();
    super::second_format::resume();
}

/// A site in the list turned out to be this user's.
fn became_owner(prefix: &str) {
    if super::second_format::address(prefix).is_some() {
        super::second_format::start_flush(prefix);
    } else {
        super::moving::check_old_site(prefix);
    }
}

/// localStorage keys for the persisted per-install site-delegate registration
/// cipher/nonce (base58-encoded). See [`site_delegate_cipher_material`].
#[cfg(target_arch = "wasm32")]
const SITE_DELEGATE_CIPHER_KEY: &str = "delta_site_delegate_cipher_v1";
#[cfg(target_arch = "wasm32")]
const SITE_DELEGATE_NONCE_KEY: &str = "delta_site_delegate_nonce_v1";

/// The (cipher, nonce) to register the site delegate with.
///
/// stdlib 0.8 removed the world-known `DelegateRequest::DEFAULT_CIPHER` /
/// `DEFAULT_NONCE` constants Delta previously passed here. They were a PUBLIC
/// 32-byte key + 24-byte nonce baked into stdlib, so every node encrypted its
/// delegate secrets at rest under a key anyone could reproduce. We replace
/// them with a random 32-byte cipher + 24-byte nonce generated once and kept
/// STABLE, so:
///
///   * Stability: `register_delegate()` fires on every (re)connect. Registering
///     the SAME delegate with DIFFERENT material would, on a node that still
///     honors the client-supplied cipher, make it unable to decrypt the previous
///     registration's secrets — bricking a site's stored signing keys / known
///     sites / state backups. A stable value avoids that.
///   * Confidentiality: the at-rest key becomes a per-install secret instead of
///     a world-known constant.
///
/// Where the material lives depends on the browser context:
///
///   * `localStorage` available (normal top-level origin): persisted there, so it
///     is stable ACROSS reloads and restarts, per browser profile.
///   * `localStorage` unavailable — the production gateway iframe runs with an
///     opaque origin, so `window.localStorage` THROWS and both load/persist
///     silently no-op. In that case we fall back to a page-lifetime in-memory
///     value ([`in_memory_cipher_material`]) so the delegate re-registers with
///     identical material on every reconnect within the page's lifetime (it is
///     not stable across a full page RELOAD there).
///
/// NOTE — on a node built against stdlib-0.8 core, this cipher/nonce are IGNORED
/// server-side: the node derives a per-delegate DEK from its own KEK, and
/// decrypts pre-0.8 secrets written under the old world-known cipher via a
/// built-in legacy fallback. So migration of OLD delegate secrets does NOT
/// depend on Delta supplying any particular key, and cross-reload rotation of
/// the client value is harmless on the 0.8 fleet. The client cipher only still
/// matters on a pre-0.8 node that honors the client-supplied value — see the
/// equivalent River analysis (freenet/river#394) for the full assessment.
#[cfg(target_arch = "wasm32")]
fn site_delegate_cipher_material() -> ([u8; 32], [u8; 24]) {
    // 1. Prefer localStorage where available — it survives reloads/restarts.
    if let Some((cipher, nonce)) = load_persisted_cipher_material() {
        return (cipher, nonce);
    }
    // 2. localStorage missing or unreadable (e.g. the sandboxed gateway iframe).
    //    Use a page-stable process-memory value instead of generating a fresh
    //    one every call, so the delegate re-registers with identical material on
    //    every reconnect within the page's lifetime.
    let (cipher, nonce) = in_memory_cipher_material();
    // 3. Write through to localStorage when it IS available (a harmless no-op in
    //    the iframe) so a subsequent reload can recover the same value.
    persist_cipher_material(&cipher, &nonce);
    (cipher, nonce)
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    /// Process-memory fallback for the site-delegate cipher/nonce. `None` until
    /// first use; see [`in_memory_cipher_material`]. wasm is single-threaded, so
    /// this thread-local is effectively process-global for the page lifetime.
    static IN_MEMORY_CIPHER_MATERIAL: std::cell::RefCell<Option<([u8; 32], [u8; 24])>> =
        const { std::cell::RefCell::new(None) };
}

/// Page-stable process-memory cipher/nonce, used when `localStorage` is
/// unavailable (the sandboxed gateway iframe). Generated once on first use and
/// returned unchanged thereafter.
#[cfg(target_arch = "wasm32")]
fn in_memory_cipher_material() -> ([u8; 32], [u8; 24]) {
    IN_MEMORY_CIPHER_MATERIAL.with(|cell| {
        *cell
            .borrow_mut()
            .get_or_insert_with(generate_cipher_material)
    })
}

/// Generate a fresh random (cipher, nonce). `OsRng` routes through the UI's
/// `getrandom` backend (`window.crypto.getRandomValues` on wasm; the OS entropy
/// pool natively), so this is a CSPRNG on every target.
#[cfg(any(target_arch = "wasm32", test))]
fn generate_cipher_material() -> ([u8; 32], [u8; 24]) {
    use rand::RngCore;
    let mut cipher = [0u8; 32];
    let mut nonce = [0u8; 24];
    let mut rng = rand::rngs::OsRng;
    rng.fill_bytes(&mut cipher);
    rng.fill_bytes(&mut nonce);
    (cipher, nonce)
}

#[cfg(target_arch = "wasm32")]
fn load_persisted_cipher_material() -> Option<([u8; 32], [u8; 24])> {
    let window = web_sys::window()?;
    let storage = window.local_storage().ok()??;
    let cipher_b58 = storage.get_item(SITE_DELEGATE_CIPHER_KEY).ok()??;
    let nonce_b58 = storage.get_item(SITE_DELEGATE_NONCE_KEY).ok()??;
    let cipher: [u8; 32] = bs58::decode(&cipher_b58).into_vec().ok()?.try_into().ok()?;
    let nonce: [u8; 24] = bs58::decode(&nonce_b58).into_vec().ok()?.try_into().ok()?;
    Some((cipher, nonce))
}

#[cfg(target_arch = "wasm32")]
fn persist_cipher_material(cipher: &[u8; 32], nonce: &[u8; 24]) {
    if let Some(window) = web_sys::window() {
        if let Ok(Some(storage)) = window.local_storage() {
            let _ = storage.set_item(
                SITE_DELEGATE_CIPHER_KEY,
                &bs58::encode(cipher).into_string(),
            );
            let _ = storage.set_item(SITE_DELEGATE_NONCE_KEY, &bs58::encode(nonce).into_string());
        }
    }
}

/// Store a signing key in the delegate's secret storage, keyed by site prefix.
pub fn store_signing_key(key_bytes: &[u8; 32], prefix: Option<&str>) {
    // Track that this prefix has a key in the current delegate
    if let Some(p) = prefix {
        CURRENT_KEY_PREFIXES.with_mut(|prefixes| {
            if !prefixes.contains(&p.to_string()) {
                prefixes.push(p.to_string());
            }
        });
    }
    let request = delta_core::DelegateRequest::StoreSigningKey {
        key_bytes: key_bytes.to_vec(),
        prefix: prefix.map(|s| s.to_string()),
    };
    send_delegate_request(&request);
}

/// Save this tab's known sites to the current delegate, keeping stored sites
/// this tab has not seen.
///
/// `StoreKnownSites` replaces the whole stored list, and this tab's copy can be
/// out of date: "Move to my peer" and other Delta tabs write the list too. So
/// this only asks for the stored list. The reply lands in the `KnownSites` arm
/// of [`handle_delegate_response`], which merges it into this tab under the
/// usual rules (what this tab holds or has removed wins, anything else is
/// added) and then calls [`store_pending_known_sites`].
///
/// The delegate has no merge request, and adding one would re-key it, so a
/// write landing between that read and our store is still lost. That gap is
/// one round trip; before, it was the life of the tab. The cost is that
/// closing the tab within that round trip loses this save.
///
/// For a site both sides know, this tab still wins, so a stale tab can undo
/// another tab's rename or removal of it.
pub fn save_known_sites() {
    *KNOWN_SITES_SAVE_PENDING.write() = true;
    *KNOWN_SITES_SAVES.write() += 1;
    load_known_sites();
}

/// Finish a pending [`save_known_sites`]. Call only once the current delegate's
/// list has been merged into `SITES` and `REMOVED_PREFIXES`.
fn store_pending_known_sites() {
    if KNOWN_SITES_SAVE_PENDING.with_mut(std::mem::take) {
        store_known_sites();
    }
}

/// Save again if anything was saved after `KNOWN_SITES_SAVES` read `mark`.
///
/// The secret migration does its own read-merge-write of the same list. If its
/// read is answered before a save's store arrives, its store lands second and
/// drops what that save added, so the migration calls this when it is done.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
fn resave_known_sites_if_saved_since(mark: u64) {
    if *KNOWN_SITES_SAVES.peek() != mark {
        save_known_sites();
    }
}

/// Replace the delegate's stored list with this tab's sites and removals.
///
/// Tombstones for removed sites are stored alongside real entries (using a
/// sentinel name) so that deletions survive a page refresh. Without this,
/// a legacy delegate responding with old KnownSites could resurrect sites
/// the user explicitly removed.
fn store_known_sites() {
    let sites = state::SITES.read();
    let mut records: Vec<delta_core::KnownSiteRecord> = sites
        .values()
        .map(|s| delta_core::KnownSiteRecord {
            prefix: s.prefix.clone(),
            name: s.name.clone(),
            is_owner: s.role == state::SiteRole::Owner,
            contract_key_b58: super::second_format::record_key(s),
        })
        .collect();
    let live_prefixes: std::collections::HashSet<String> = sites.keys().cloned().collect();
    drop(sites);
    for removed_prefix in state::REMOVED_PREFIXES.read().iter() {
        // Belt and braces: if a prefix is somehow both live and tombstoned
        // (e.g. add/remove race), never serialize the tombstone — a live
        // site wins. `clear_tombstone` is the primary defense; this
        // prevents a persisted contradiction if it is ever bypassed.
        if live_prefixes.contains(removed_prefix) {
            continue;
        }
        records.push(delta_core::KnownSiteRecord::tombstone(removed_prefix));
    }
    let request = delta_core::DelegateRequest::StoreKnownSites { sites: records };
    send_delegate_request(&request);
}

/// Request the delegate to load known sites.
fn load_known_sites() {
    let request = delta_core::DelegateRequest::GetKnownSites;
    send_delegate_request(&request);
}

/// Ask the delegate to sign a page. The response will be handled by
/// `handle_delegate_response` which sends the UPDATE to the network.
pub fn request_sign_page(
    site_prefix: &str,
    contract_key: ContractKey,
    page_id: PageId,
    title: String,
    content: String,
    updated_at: u64,
    order: u32,
) {
    if super::second_format::address(site_prefix).is_some() {
        let page = UnsignedPage {
            id: page_id,
            stamp: updated_at,
            body: PageBody::Live {
                title,
                content,
                order,
            },
        };
        return super::second_format::submit(site_prefix, vec![page]);
    }
    // Register pending update so the response handler knows where to send it
    PENDING_UPDATES
        .write()
        .insert((site_prefix.to_string(), page_id), contract_key);

    let request = delta_core::DelegateRequest::SignPage {
        page_id,
        title,
        content,
        updated_at,
        order,
        prefix: Some(site_prefix.to_string()),
    };
    send_signing_request(&request);
}

/// Ask the delegate to sign a page deletion.
pub fn request_sign_deletion(
    site_prefix: &str,
    contract_key: ContractKey,
    page_id: PageId,
    deleted_at: u64,
) {
    if super::second_format::address(site_prefix).is_some() {
        let page = UnsignedPage {
            id: page_id,
            stamp: deleted_at,
            body: PageBody::Deleted,
        };
        return super::second_format::submit(site_prefix, vec![page]);
    }
    PENDING_UPDATES
        .write()
        .insert((site_prefix.to_string(), page_id), contract_key);

    let request = delta_core::DelegateRequest::SignPageDeletion {
        page_id,
        deleted_at,
        prefix: Some(site_prefix.to_string()),
    };
    send_signing_request(&request);
}

/// Ask the delegate to sign a config update (e.g. rename).
pub fn request_sign_config(site_prefix: &str, contract_key: ContractKey, new_name: String) {
    *PENDING_CONFIG.write() = Some(contract_key);

    let sites = state::SITES.read();
    let config = if let Some(site) = sites.get(site_prefix) {
        site.state.config.config.clone()
    } else {
        return;
    };
    drop(sites);

    let request = delta_core::DelegateRequest::SignConfig {
        config,
        prefix: Some(site_prefix.to_string()),
    };
    send_signing_request(&request);
    let _ = new_name; // name already set in config
}

/// Ask the delegate for the stored public key (checks if key exists).
fn request_public_key() {
    let request = delta_core::DelegateRequest::GetPublicKey;
    send_delegate_request(&request);
}

/// Compute the current delegate key.
pub(super) fn current_delegate_key() -> DelegateKey {
    let delegate_code = DelegateCode::from(SITE_DELEGATE_WASM.to_vec());
    let params = Parameters::from(Vec::<u8>::new());
    let delegate = Delegate::from((&delegate_code, &params));
    delegate.key().clone()
}

/// Whether the real `KnownSites` records of this earlier delegate are unioned
/// into the current view once the current delegate is authoritative (see the
/// KnownSites handler for the generation-aware rationale).
fn live_records_count(responding_key: &DelegateKey) -> bool {
    legacy_generation_of(responding_key)
        .is_some_and(|g| g as u32 >= super::delegate_migration::LIVE_RECORDS_FROM)
}

/// Whether a legacy delegate with `capabilities` can deserialize `request`.
///
/// A request an old WASM cannot deserialize does not come back as data: the
/// delegate fails (`unknown variant ...`), the node logs it at ERROR and
/// reports a client-API error the UI drops. So sending it recovers nothing and
/// costs the gateway a delegate execution plus an ERROR line on every page
/// load (freenet/delta#112). [`PredecessorCapabilities`] is the per-generation
/// table, established from the WASM blobs themselves.
///
/// Every variant is listed so a new request forces a decision here. Writes and
/// signing requests are never sent to a legacy delegate (see `signing_target`),
/// so they are `false`.
fn legacy_understands(
    capabilities: PredecessorCapabilities,
    request: &delta_core::DelegateRequest,
) -> bool {
    use delta_core::DelegateRequest as R;
    match request {
        R::GetPublicKey => true,
        R::GetKnownSites => capabilities.known_sites,
        R::GetSigningKey => capabilities.signing_key,
        R::GetSiteState { .. } => capabilities.site_state,
        R::GetSigningKeyForPrefix { .. } => capabilities.per_prefix_key,
        R::StoreSigningKey { .. }
        | R::SignPage { .. }
        | R::SignPageDeletion { .. }
        | R::SignConfig { .. }
        | R::StoreKnownSites { .. }
        | R::StoreSiteState { .. } => false,
    }
}

/// The key of legacy generation `generation` (its index in `LEGACY_DELEGATES`).
fn legacy_delegate_key(generation: usize) -> DelegateKey {
    let (key_bytes, code_hash_bytes) = &LEGACY_DELEGATES[generation];
    DelegateKey::new(*key_bytes, CodeHash::new(*code_hash_bytes))
}

/// The generation index of `key` in `LEGACY_DELEGATES`, or `None` when it is
/// not a legacy delegate (the current one, or unknown).
pub(super) fn legacy_generation_of(key: &DelegateKey) -> Option<usize> {
    LEGACY_DELEGATES
        .iter()
        .position(|(key_bytes, code_hash_bytes)| {
            key.bytes() == key_bytes.as_slice() && **key.code_hash() == *code_hash_bytes
        })
}

/// Whether `key` can deserialize `request`. A key that is not a known legacy
/// generation is assumed capable: that keeps the pre-#112 behaviour for it, and
/// a wrongly-assumed capability costs one failing request, while a
/// wrongly-denied one would silently skip data.
fn delegate_understands(key: &DelegateKey, request: &delta_core::DelegateRequest) -> bool {
    match legacy_generation_of(key) {
        Some(generation) => legacy_understands(
            PredecessorCapabilities::of_generation(generation as u32),
            request,
        ),
        None => true,
    }
}

/// The legacy delegates, oldest first, that can deserialize `request`. Every
/// legacy fan-out goes through this, so none sends a request a generation
/// cannot decode.
fn legacy_targets(request: &delta_core::DelegateRequest) -> Vec<DelegateKey> {
    (0..LEGACY_DELEGATES.len())
        .filter(|&generation| {
            legacy_understands(
                PredecessorCapabilities::of_generation(generation as u32),
                request,
            )
        })
        .map(legacy_delegate_key)
        .collect()
}

/// The per-prefix `GetSiteState` follow-ups to send to `responding_key` after
/// it answered `GetKnownSites` with `prefixes`. Empty when that delegate cannot
/// deserialize `GetSiteState` (V3/V4 answer `GetKnownSites` but never stored a
/// backup), so nothing is lost by not asking.
fn site_state_follow_ups(
    responding_key: &DelegateKey,
    prefixes: &[String],
) -> Vec<delta_core::DelegateRequest> {
    prefixes
        .iter()
        .map(|prefix| delta_core::DelegateRequest::GetSiteState {
            prefix: prefix.clone(),
        })
        .filter(|req| delegate_understands(responding_key, req))
        .collect()
}

/// The legacy sweep's dispatch list: `(generation, delegate, request)`.
///
/// Generation-major, newest first, in the fixed `GetPublicKey` /
/// `GetKnownSites` / `GetSigningKey` order — the order is load-bearing, see the
/// NOTE in [`fire_legacy_migration`]. Requests a generation cannot deserialize
/// are left out.
fn legacy_sweep_plan() -> Vec<(usize, DelegateKey, delta_core::DelegateRequest)> {
    let requests = [
        delta_core::DelegateRequest::GetPublicKey,
        delta_core::DelegateRequest::GetKnownSites,
        delta_core::DelegateRequest::GetSigningKey,
    ];
    let mut plan = Vec::new();
    for generation in (0..LEGACY_DELEGATES.len()).rev() {
        let capabilities = PredecessorCapabilities::of_generation(generation as u32);
        for request in &requests {
            if legacy_understands(capabilities, request) {
                plan.push((generation, legacy_delegate_key(generation), request.clone()));
            }
        }
    }
    plan
}

/// How long to keep saying we are still looking after the current delegate has
/// answered. Strictly a UI settle deadline — does NOT seal `LEGACY_SWEEP`.
#[cfg(target_arch = "wasm32")]
const DISCOVERY_SETTLE_GRACE_MS: u64 = 6_000;

/// Minimum uninterrupted window after dispatching the hand-rolled legacy sweep
/// before probing current-delegate liveness to seal `LEGACY_SWEEP` as
/// `Completed`. Kept longer than both `DISCOVERY_SETTLE_GRACE_MS` (6 s) and
/// `delegate_migration::wasm_transport::REPLY_TIMEOUT_MS` (10 s) so cold
/// wasmtime compilation and `GetSiteState` follow-ups finish before sealing.
#[cfg(target_arch = "wasm32")]
const LEGACY_SWEEP_COMPLETION_MS: u64 = 15_000;

/// How long to wait for the current-delegate liveness reply after
/// `LEGACY_SWEEP_COMPLETION_MS` before retrying or refusing to seal
/// `LEGACY_SWEEP`. Matches `delegate_migration::wasm_transport::REPLY_TIMEOUT_MS`
/// (10 s) so piggybacking on an in-flight successor request never times out
/// prematurely.
#[cfg(target_arch = "wasm32")]
const LIVENESS_PING_TIMEOUT_MS: u64 = 10_000;

/// Maximum acceptable wall-clock overshoot on `LEGACY_SWEEP_COMPLETION_MS`
/// before treating the wait as browser/OS suspend drift and repeating the
/// completion window rather than sealing immediately on wake.
#[cfg(target_arch = "wasm32")]
const SWEEP_SUSPEND_DRIFT_ALLOWANCE_MS: f64 = 10_000.0;

/// Hard stop on the "looking for your sites" state, armed at page load, for the
/// case where the current delegate never answers at all.
///
/// Deliberately generous: #52 measured a recovery window of minutes, and
/// flipping to the newcomer welcome while recovery is still running is the exact
/// harm this whole change exists to remove. The cost of erring long is that a
/// genuine first-time user sees "Looking for your sites" for a while — with the
/// "Get Started" button live throughout, so they are never blocked.
#[cfg(target_arch = "wasm32")]
const DISCOVERY_SETTLE_FALLBACK_MS: u64 = 90_000;

/// Whether the settle grace timer has already been armed (it is idempotent, but
/// re-arming on every response would keep pushing the deadline out).
static DISCOVERY_SETTLE_ARMED: GlobalSignal<bool> = GlobalSignal::new(|| false);

/// Monotonic id of the current discovery round.
///
/// Settle timers are `spawn_local` tasks with no cancellation handle, so the
/// only way to retire one is to make it check on wake whether it still belongs
/// to the round it was armed for. A reconnect starts a NEW round, and every
/// timer from the old one must become a no-op.
///
/// Deliberately a plain atomic rather than a `GlobalSignal`: nothing renders
/// from it (it is a cancellation token, not reactive state), and it must be
/// readable from a plain `#[test]` so the arm/reset/fire sequence can actually
/// be driven. A `GlobalSignal` needs a Dioxus runtime, which is why every other
/// test around this code is either a pure function or a source scrape.
static DISCOVERY_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The round id a timer should stamp itself with as it arms.
fn current_discovery_generation() -> u64 {
    DISCOVERY_GENERATION.load(std::sync::atomic::Ordering::SeqCst)
}

/// Start a new discovery round, retiring every timer already in flight.
fn begin_new_discovery_generation() {
    DISCOVERY_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
}

/// Whether a timer armed for `armed_generation` may still settle discovery.
///
/// **Idempotence is the wrong property here.** `settle_site_discovery` is
/// idempotent, so double-settling is harmless — but that says nothing about
/// WHICH round a callback belongs to. Without this check, a grace timer armed
/// before a socket drop wakes up mid-way through the SECOND sweep and settles
/// it, putting the bare "Welcome to Delta" back on screen during recovery: the
/// exact screen this change exists to remove, in the exact scenario the
/// reconnect path exists to handle. The 90 s fallback has the same shape, and
/// because the reset arms a fresh one, a flapping socket accumulates them.
fn settle_timer_may_fire(armed_generation: u64) -> bool {
    armed_generation == current_discovery_generation()
}

/// Arm the "discovery is over" timer once the current delegate has answered —
/// which is also the moment the legacy sweep is dispatched. Until discovery
/// settles the UI shows a recovery message instead of the bare "Welcome to
/// Delta" empty state (#52).
fn arm_discovery_settle_if_ready() {
    if !*CURRENT_KNOWN_SITES_ANSWERED.read() {
        return;
    }
    let already_armed = DISCOVERY_SETTLE_ARMED.with_mut(|armed| std::mem::replace(armed, true));
    if !already_armed {
        let generation = current_discovery_generation();
        #[cfg(not(target_arch = "wasm32"))]
        let _ = generation;
        #[cfg(target_arch = "wasm32")]
        wasm_bindgen_futures::spawn_local(async move {
            // 1. UI settle deadline (6 s): ends the "Looking for your sites"
            //    spinner once the normal round-trip window passes, unless a
            //    known send failure occurred in this round. Does NOT seal
            //    `LEGACY_SWEEP`. Track wall-clock overshoot so OS sleep right
            //    after dispatch does not shorten the completion window.
            let grace_start_ms = js_sys::Date::now();
            gloo_timers::future::sleep(std::time::Duration::from_millis(DISCOVERY_SETTLE_GRACE_MS))
                .await;
            let grace_elapsed_ms = js_sys::Date::now() - grace_start_ms;
            let grace_drifted = grace_elapsed_ms
                > DISCOVERY_SETTLE_GRACE_MS as f64 + SWEEP_SUSPEND_DRIFT_ALLOWANCE_MS;
            if !grace_drifted
                && settle_timer_may_fire(generation)
                && !LEGACY_SWEEP.has_send_failure(generation)
            {
                state::settle_site_discovery();
            }

            // 2. Sweep completion check (15 s total + live current-delegate
            //    reply): prove the socket is still connected AND the node is
            //    actively answering before sealing `LEGACY_SWEEP` as Completed.
            //    A half-open TCP stall or suspended tab leaves
            //    `CONNECTION_STATUS == Connected` while dropping frames, so
            //    wall-clock time alone must never seal completion. If the ping
            //    times out under transient congestion (or tab suspend drift),
            //    wait another window and re-check rather than stranding
            //    `LEGACY_SWEEP` in `InFlight` for hours.
            let remaining_ms = if grace_drifted {
                LEGACY_SWEEP_COMPLETION_MS
            } else {
                LEGACY_SWEEP_COMPLETION_MS.saturating_sub(DISCOVERY_SETTLE_GRACE_MS)
            };
            let mut wait_ms = remaining_ms;
            loop {
                let sleep_start_ms = js_sys::Date::now();
                gloo_timers::future::sleep(std::time::Duration::from_millis(wait_ms)).await;
                if !settle_timer_may_fire(generation)
                    || LEGACY_SWEEP.has_send_failure(generation)
                    || !matches!(
                        &*super::connection::CONNECTION_STATUS.read(),
                        super::connection::ConnectionStatus::Connected
                    )
                {
                    return;
                }
                let elapsed_ms = js_sys::Date::now() - sleep_start_ms;
                if elapsed_ms > wait_ms as f64 + SWEEP_SUSPEND_DRIFT_ALLOWANCE_MS {
                    // Tab/OS slept across the completion window; give the
                    // live node a fresh completion window before sealing.
                    wait_ms = LEGACY_SWEEP_COMPLETION_MS;
                    continue;
                }
                let seq_before = current_delegate_reply_seq();
                // Avoid sending a concurrent `GetPublicKey` if `SECRET_MIGRATION`
                // is actively awaiting a reply from `current_delegate_key()`; its
                // own arriving reply will advance `CURRENT_DELEGATE_REPLY_SEQ`.
                if !super::delegate_migration::wasm_transport::has_pending_for(
                    &current_delegate_key(),
                ) {
                    request_public_key();
                }
                let ping_start_ms = js_sys::Date::now();
                gloo_timers::future::sleep(std::time::Duration::from_millis(
                    LIVENESS_PING_TIMEOUT_MS,
                ))
                .await;
                if !settle_timer_may_fire(generation) || LEGACY_SWEEP.has_send_failure(generation) {
                    return;
                }
                let ping_elapsed_ms = js_sys::Date::now() - ping_start_ms;
                if ping_elapsed_ms
                    > LIVENESS_PING_TIMEOUT_MS as f64 + SWEEP_SUSPEND_DRIFT_ALLOWANCE_MS
                {
                    wait_ms = LEGACY_SWEEP_COMPLETION_MS;
                    continue;
                }
                if current_delegate_reply_seq() > seq_before
                    && matches!(
                        &*super::connection::CONNECTION_STATUS.read(),
                        super::connection::ConnectionStatus::Connected
                    )
                {
                    LEGACY_SWEEP.mark_completed(generation);
                    state::settle_site_discovery();
                    return;
                }
                wait_ms = LEGACY_SWEEP_COMPLETION_MS;
            }
        });
    }
}

/// Reset an INTERRUPTED legacy sweep so the next reconnect re-runs it, while
/// leaving a COMPLETED sweep alone (freenet/delta#57).
///
/// If the socket dies after the sweep was dispatched but before it finished
/// its completion window (`LEGACY_SWEEP_COMPLETION_MS`) and live
/// current-delegate reply check (`SweepPhase::InFlight`), its replies may be
/// lost and the reconnect's fresh `KnownSites` round would otherwise skip the
/// sweep — leaving a returning user with no route to their sites short of a
/// full reload (#53). Conversely, if the sweep ALREADY completed cleanly
/// (`SweepPhase::Completed`), re-running ~25 legacy probes plus follow-ups on
/// every later reconnect hammers a flapping node for nothing.
///
/// We still do NOT use `CURRENT_SITES_LOADED` as the completion signal: that
/// flag is set whenever the current delegate holds any record, which says
/// nothing about whether legacy replies arrived. Completion requires the
/// sweep's own round to survive `LEGACY_SWEEP_COMPLETION_MS` with zero send
/// failures AND receive a live current-delegate reply proving the socket is
/// not half-open.
///
/// The `freenet-migrate` secret walk (`SECRET_MIGRATION`) is tracked
/// independently: it takes longer than `LEGACY_SWEEP`'s completion window on
/// nodes with uninstalled predecessors, so a disconnect mid-walk aborts its
/// pending transport slot and resets only the secret walk without reopening UI
/// discovery or re-running an already-completed hand-rolled sweep.
pub fn reset_legacy_migration_for_reconnect() {
    if SECRET_MIGRATION.on_disconnect() {
        begin_new_secret_migration_generation();
        #[cfg(target_arch = "wasm32")]
        super::delegate_migration::wasm_transport::abort_pending();
    }

    if LEGACY_SWEEP.on_disconnect() {
        log(
            "Delta: connection dropped mid-recovery; will re-probe legacy delegates \
             on reconnect",
        );
        *CURRENT_KNOWN_SITES_ANSWERED.write() = false;
        *DISCOVERY_SETTLE_ARMED.write() = false;
        state::reopen_site_discovery();

        // ORDER MATTERS. Start the new round FIRST, so every timer still
        // sleeping from the previous one is retired before anything new is
        // armed. Reversed, the fresh fallback below would stamp itself with
        // the OLD round and retire itself an instant later.
        //
        // This is not belt-and-braces. Without it, the grace timer armed
        // before the socket dropped wakes during the SECOND sweep and
        // settles it, showing the bare "Welcome to Delta" mid-recovery —
        // the screen this change removes, in the scenario this function
        // handles. Note that "settling is idempotent" does NOT cover this:
        // idempotence says nothing about which round a callback belongs to.
        begin_new_discovery_generation();

        // The page-load fallback has very likely fired by now, and a
        // reopened discovery with no deadline would strand the spinner if
        // the second sweep also fails. Arm a fresh one. Accumulating
        // fallbacks across a flapping socket is harmless because each is
        // stamped with its round and all but the current one no-op.
        arm_discovery_fallback();
    }
}

/// Arm the hard fallback that ends the "looking for your sites" state no matter
/// what happens. Called from app start, and again whenever a reconnect starts a
/// new discovery round.
///
/// Stamped with the round it was armed for, so a fallback left over from an
/// earlier round cannot settle a later one.
pub fn arm_discovery_fallback() {
    let generation = current_discovery_generation();
    #[cfg(not(target_arch = "wasm32"))]
    let _ = generation;
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(async move {
        gloo_timers::future::sleep(std::time::Duration::from_millis(
            DISCOVERY_SETTLE_FALLBACK_MS,
        ))
        .await;
        if settle_timer_may_fire(generation) {
            state::settle_site_discovery();
        }
    });
}

/// Handle a delegate response — route signed objects to the network.
pub fn handle_delegate_response(responding_key: DelegateKey, values: Vec<OutboundDelegateMsg>) {
    let is_legacy = responding_key != current_delegate_key();
    // Only a registration is answered without any message.
    if values.is_empty() && !is_legacy {
        delegate_registered();
    }
    for msg in values {
        if let OutboundDelegateMsg::ApplicationMessage(app_msg) = msg {
            let response: DelegateResponse = match from_reader(app_msg.payload.as_slice()) {
                Ok(r) => r,
                Err(e) => {
                    if let Ok(reply) = from_reader::<SiteReply, _>(app_msg.payload.as_slice()) {
                        if !is_legacy {
                            super::second_format::transport::answered(reply);
                        }
                        continue;
                    }
                    log(&format!(
                        "Delta: failed to deserialize delegate response: {e}"
                    ));
                    continue;
                }
            };
            if !is_legacy {
                note_current_delegate_reply();
            } else if let Some(gen) = legacy_generation_of(&responding_key) {
                note_observed_legacy_generation(gen);
            }
            // Before the migration or anything below sees it.
            let response = match legacy_generation_of(&responding_key) {
                Some(gen) => super::old_replies::signed_part(gen as u32, response),
                None => response,
            };
            // Offer the reply to any in-flight `freenet-migrate` round-trip, and
            // then FALL THROUGH to the normal handling regardless.
            //
            // Delta's delegate protocol has no request ids — adding one would
            // change the delegate WASM and re-key it, the exact event this
            // migration exists to survive — so the migration correlates replies
            // by (delegate key, reply kind, and whatever identity the reply
            // itself carries); see `delegate_migration::correlation` for why
            // kind alone is not sound while this sweep runs concurrently.
            //
            // The fall-through is load-bearing, not laziness. The hand-rolled
            // sweep in `fire_legacy_migration` runs CONCURRENTLY with the
            // migration, from this same trigger, and probes the same legacy
            // delegates with overlapping request kinds. If the migration
            // CONSUMED a reply, the sweep would never see it: a stolen
            // `KnownSites` reply would silently skip the sweep's restore for
            // that generation, so a legacy site would not appear in the UI on
            // the first load after a re-key — a user-visible regression caused
            // purely by adding the migration. Falling through keeps the
            // adoption strictly ADDITIVE.
            //
            // Double-handling is safe: the sweep's handlers are exactly the ones
            // that already run for these replies today, and all of them are
            // idempotent (tombstone-aware site merge, per-prefix key re-store,
            // tombstone-aware state reconcile). They can send requests of their
            // own, whose replies must not be taken for the migration's: see
            // `correlation`.
            crate::freenet_api::delegate_migration::wasm_transport::offer_response(
                &responding_key,
                &response,
            );

            match response {
                DelegateResponse::KeyStored => {
                    log("Delta: signing key stored in delegate");
                    // CURRENT_KEY_PREFIXES is updated optimistically in store_signing_key
                    if !is_legacy {
                        super::moving::check_owned_sites();
                    }
                }
                // A slot that was cleared: see `old_copies`.
                DelegateResponse::SigningKey(key) if key == super::old_copies::BLANK_KEY => {}
                DelegateResponse::PublicKey(vk) if super::old_copies::is_blank(&vk) => {}
                DelegateResponse::SigningKey(key_bytes) => {
                    log("Delta: received signing key from delegate");
                    // Store key in current delegate with its prefix (migrates from legacy)
                    let exported =
                        crate::components::export_key::take_second_format_key(&key_bytes);
                    if exported {
                        continue;
                    }
                    if let Ok(key_arr) = <[u8; 32]>::try_from(key_bytes.as_slice()) {
                        let sk = ed25519_dalek::SigningKey::from_bytes(&key_arr);
                        let prefix = delta_core::pubkey_to_prefix(&sk.verifying_key());
                        store_signing_key(&key_arr, Some(&prefix));
                    }
                    // Also handle export if the export modal is showing
                    crate::components::export_key::handle_signing_key_response(key_bytes);
                }
                DelegateResponse::PublicKey(vk) => {
                    let prefix = delta_core::pubkey_to_prefix(&vk);
                    if is_legacy {
                        // A legacy delegate holds a (single-slot) signing key.
                        // We do NOT record it for routing: signing NEVER goes
                        // to a legacy delegate (a legacy delegate lacking THIS
                        // prefix's per-prefix key would sign this site's content
                        // with another site's single-slot key -> cross-site
                        // corruption). The per-prefix key export migration
                        // copies the key onto the current delegate instead.
                        log(&format!(
                            "Delta: legacy delegate reports a signing key for site {prefix} \
                             (not used for routing; key is migrated to the current delegate)"
                        ));
                    } else {
                        log(&format!(
                            "Delta: current delegate has key for site {prefix}"
                        ));
                        *HAS_CURRENT_LEGACY_KEY.write() = true;
                    }
                    // Record this prefix as owned (resolves race with KnownSites)
                    OWNER_PREFIXES.with_mut(|prefixes| {
                        if !prefixes.contains(&prefix) {
                            prefixes.push(prefix.clone());
                        }
                    });
                    // Mark the site as owner if it exists already. Check under
                    // a read guard first so a no-op `PublicKey` reply never
                    // acquires `SITES.write()` — Dioxus notifies subscribers on
                    // every `write()` drop even when nothing changed, which
                    // churns every subscriber and re-seeds the editor textarea
                    // value (#69).
                    let needs_update = state::SITES.read().get(&prefix).is_some_and(|site| {
                        site.role != state::SiteRole::Owner || site.owner_pubkey != vk.to_bytes()
                    });
                    if needs_update {
                        if let Some(site) = state::SITES.write().get_mut(&prefix) {
                            site.role = state::SiteRole::Owner;
                            site.owner_pubkey = vk.to_bytes();
                        }
                        became_owner(&prefix);
                        // An earlier delegate says so only until it is cleared.
                        save_known_sites();
                    }
                }
                DelegateResponse::SignedPage { page_id, page } => {
                    log(&format!("Delta: delegate signed page {page_id}"));
                    // Find the pending update and send to network
                    handle_signed_page(page_id, page);
                }
                DelegateResponse::SignedDeletion(deletion) => {
                    log(&format!(
                        "Delta: delegate signed deletion for page {}",
                        deletion.page_id
                    ));
                    handle_signed_deletion(deletion);
                }
                DelegateResponse::SignedConfig(signed_config) => {
                    log(&format!(
                        "Delta: delegate signed config v{}",
                        signed_config.config.version
                    ));
                    handle_signed_config(signed_config);
                }
                DelegateResponse::SitesStored => {
                    log("Delta: known sites saved to delegate");
                }
                DelegateResponse::KnownSites(records) => {
                    // Split tombstones out first — they populate
                    // REMOVED_PREFIXES and must NOT be restored as sites.
                    let (tombstones, real_records): (Vec<_>, Vec<_>) = records
                        .into_iter()
                        .partition(delta_core::KnownSiteRecord::is_tombstone);

                    // Tombstone application rules:
                    //
                    // 1. Once the current delegate has responded
                    //    (CURRENT_SITES_LOADED), it is authoritative for
                    //    tombstones as well as real records — legacy
                    //    tombstones must be ignored, otherwise a legacy
                    //    delegate holding a stale removal record can
                    //    resurrect-then-re-delete a site that the user has
                    //    since explicitly re-visited. See the
                    //    "delete-then-revisit vanishes" bug.
                    //
                    // 2. A tombstone whose prefix is currently present in
                    //    SITES is ALWAYS ignored. If the user has an active
                    //    site for that prefix (e.g. they just called
                    //    visit_site / create_new_site / import_site_key),
                    //    their live intent beats any stale removal record,
                    //    even from the current delegate. `clear_tombstone`
                    //    is the primary defense; this is the guardrail for
                    //    ordering races between save_known_sites and a
                    //    load_known_sites response already in flight.
                    let tombstones_to_apply: Vec<_> = {
                        let live_sites = state::SITES.read();
                        let live_prefixes: std::collections::HashSet<&str> =
                            live_sites.keys().map(String::as_str).collect();
                        filter_applicable_tombstones(
                            &tombstones,
                            is_legacy,
                            *CURRENT_SITES_LOADED.read(),
                            &live_prefixes,
                        )
                    };
                    let skipped = tombstones.len() - tombstones_to_apply.len();
                    if !tombstones.is_empty() {
                        log(&format!(
                            "Delta: loaded {} tombstone(s) from delegate{} ({} applied, {} skipped)",
                            tombstones.len(),
                            if is_legacy { " (legacy)" } else { "" },
                            tombstones_to_apply.len(),
                            skipped
                        ));
                        state::REMOVED_PREFIXES.with_mut(|removed| {
                            for t in &tombstones_to_apply {
                                if !removed.contains(&t.prefix) {
                                    removed.push(t.prefix.clone());
                                }
                            }
                        });
                        state::SITES.with_mut(|sites| {
                            for t in &tombstones_to_apply {
                                sites.remove(&t.prefix);
                            }
                        });
                    }

                    // Generation-aware reconciliation of legacy real records.
                    //
                    // Once the current delegate is authoritative
                    // (CURRENT_SITES_LOADED), we UNION real records only from
                    // the newest legacy delegates (`LIVE_RECORDS_FROM` on),
                    // and skip OLDER ones. Rationale:
                    //   * The newest one that the node has reflects the user's
                    //     site list as of just before the current delegate's
                    //     upgrade, so it carries a genuinely-new site that was
                    //     never migrated forward (the real 0.6->0.8 case). Its
                    //     records are still filtered by REMOVED_PREFIXES and
                    //     already-live in `restore_known_sites`, so a site the
                    //     user removed under the CURRENT delegate stays removed.
                    //   * It is post-tombstone (the convention has existed since
                    //     V3), so a site removed while it was current is a
                    //     TOMBSTONE there, never a real record — unioning it
                    //     cannot resurrect a removed site.
                    //   * OLDER legacy delegates can hold a FROZEN real record
                    //     for a site removed later (a pre-tombstone removal
                    //     deleted the record only from the delegate current at
                    //     removal time), so unioning them WOULD resurrect a
                    //     removed site. We must not.
                    let skip_older_legacy = is_legacy
                        && *CURRENT_SITES_LOADED.read()
                        && !live_records_count(&responding_key);
                    if skip_older_legacy {
                        log(&format!(
                            "Delta: skipping {} known site(s) from an older legacy delegate (current authoritative)",
                            real_records.len()
                        ));
                    } else {
                        log(&format!(
                            "Delta: loaded {} known site(s) from delegate{}",
                            real_records.len(),
                            if is_legacy { " (legacy)" } else { "" }
                        ));
                        if !is_legacy {
                            // The current delegate has responded. Flip the
                            // flag whenever it holds ANY state — real
                            // records OR tombstones — because both signal
                            // "this user has initialized the current
                            // delegate, so any absent prefix is a removal,
                            // not a never-seen site." An empty-empty
                            // response means the user is pre-migration;
                            // leave the flag off so legacy migration can
                            // populate the initial state.
                            let has_any = !real_records.is_empty() || !tombstones.is_empty();
                            if has_any {
                                *CURRENT_SITES_LOADED.write() = true;
                            }
                        }
                        let has_real = !real_records.is_empty();
                        let has_tombstones = !tombstones.is_empty();
                        // Capture prefixes before restore_known_sites consumes records.
                        // Used below to fetch delegate-backed-up state from legacy delegates.
                        let legacy_prefixes: Vec<String> = if is_legacy {
                            real_records.iter().map(|r| r.prefix.clone()).collect()
                        } else {
                            Vec::new()
                        };
                        restore_known_sites(real_records);
                        // If legacy contributed ANY state — real records OR
                        // tombstones — persist the merged view to the current
                        // delegate so it survives a refresh. Without this, a
                        // legacy delegate holding ONLY tombstones would leak
                        // those tombstones back out of REMOVED_PREFIXES on
                        // next load and resurrect removed sites.
                        if is_legacy && (has_real || has_tombstones) {
                            save_known_sites();
                            *CURRENT_SITES_LOADED.write() = true;
                            // Fetch backed-up site state from this legacy
                            // delegate. If the network GETs all fail (state
                            // GC'd, node offline, etc.), the delegate backup
                            // is the only remaining copy of the user's data.
                            // handle_restored_site_state reconciles via a
                            // tombstone-aware merge, so a newer network GET
                            // always dominates a stale backup regardless of
                            // arrival order.
                            //
                            // Only where this generation understands
                            // GetSiteState (V5+): V3/V4 hold known sites but
                            // had no state backups at all, so the request
                            // could only fail (freenet/delta#112). Their sites'
                            // state still comes from the network GETs that
                            // restore_known_sites starts, and from
                            // request_site_state_backup on every V5+ legacy.
                            for req in site_state_follow_ups(&responding_key, &legacy_prefixes) {
                                send_to_delegate_key(&req, responding_key.clone());
                            }
                        }
                    }

                    // Once the current delegate has responded, it is safe
                    // to query legacy delegates: any legacy KnownSites
                    // response is now either blocked (CURRENT_SITES_LOADED
                    // is set) or merged into a fresh migration path.
                    if !is_legacy {
                        *CURRENT_KNOWN_SITES_ANSWERED.write() = true;
                        // Before the migration starts, so that its own read of
                        // the list already sees this save.
                        store_pending_known_sites();
                        // The `freenet-migrate` secret carry-forward is started
                        // from the SAME arm, and nowhere else, so it inherits the
                        // ordering invariant documented in AGENTS.md
                        // ("Known-Sites Tombstone Convention"): the current
                        // delegate has already answered, so a predecessor's reply
                        // can no longer be applied ahead of it and resurrect a
                        // site the user removed.
                        start_delegate_secret_migration();
                        fire_legacy_migration();
                    }
                    arm_discovery_settle_if_ready();
                }
                DelegateResponse::SiteStateStored => {
                    log("Delta: site state backed up to delegate");
                }
                DelegateResponse::SiteState {
                    prefix,
                    state_bytes,
                } => {
                    log(&format!(
                        "Delta: restoring site {prefix} from delegate backup"
                    ));
                    if super::second_format::address(&prefix).is_some() {
                        super::second_format::restored(&prefix, &state_bytes, is_legacy);
                        continue;
                    }
                    if !is_legacy {
                        backup_arrived(&prefix, Some(&state_bytes));
                    }
                    handle_restored_site_state(&prefix, &state_bytes);
                    if !is_legacy {
                        save_backup(&prefix, &state_bytes);
                    }
                    super::moving::check_old_site(&prefix);
                }
                DelegateResponse::Error(e) => {
                    log(&format!("Delta: delegate error: {e}"));
                    // The stored list cannot be read, so there is nothing to
                    // merge and a pending save would never complete. Replace it.
                    if !is_legacy && e.starts_with(ERR_KNOWN_SITES_DECODE_PREFIX) {
                        store_pending_known_sites();
                    }
                    if let (false, Some(prefix)) = (is_legacy, e.strip_prefix(ERR_NO_BACKUP)) {
                        backup_arrived(prefix, None);
                        save_backup(prefix, &[]);
                    }
                }
            }
        }
    }
}

/// After receiving a signed page from the delegate, update local state and send to network.
///
/// Routing derives the owning site from the page signature itself: every
/// `Page::verify` checks against an owner pubkey, and only the owner who
/// actually signed it will verify. This is safe because nothing broadcasts
/// mis-keyed objects — every signing request goes to a single delegate that
/// holds THIS site's key (current, or the confirmed legacy single-slot
/// delegate), so a signed page can only verify against its true owner. It is
/// robust to multiple in-flight requests, site switches, and out-of-order
/// responses without a delegate WASM change. (See AGENTS.md
/// "Delegate-response routing MUST use signature verification".)
fn handle_signed_page(page_id: PageId, page: delta_core::Page) {
    let Some((prefix, contract_key)) = find_owner_for_signed_page(&page, page_id) else {
        log(&format!(
            "Delta: signed page {page_id} doesn't verify against any known owner — dropping"
        ));
        return;
    };

    // Don't resurrect a page the user just tombstoned. If the user
    // deletes a page after the delegate started signing it, the
    // signed response can race with the deletion's tombstone; without
    // this guard the local state would silently re-add the page and
    // a fresh page-UPDATE would compete with the deletion-UPDATE on
    // the network. (#17 skeptical review)
    {
        let sites = state::SITES.read();
        if sites
            .get(&prefix)
            .map(|s| s.state.deleted_pages.contains_key(&page_id))
            .unwrap_or(false)
        {
            log(&format!(
                "Delta: signed page {page_id} was tombstoned before delegate responded — dropping"
            ));
            return;
        }
    }

    {
        let mut sites = state::SITES.write();
        if let Some(site) = sites.get_mut(&prefix) {
            let page_changed = site.state.pages.get(&page_id) != Some(&page);
            if page_changed {
                site.state.pages.insert(page_id, page.clone());
                if page_id >= site.state.next_page_id {
                    site.state.next_page_id = page_id + 1;
                }
            }
        }
    }

    let mut updates = BTreeMap::new();
    updates.insert(page_id, page);
    let delta = delta_core::SiteStateDelta {
        config: None,
        page_updates: updates,
        page_deletions: Vec::new(),
    };
    super::operations::update_site(&contract_key, &delta);
    backup_site(&prefix);
    super::moving::check_old_site(&prefix);

    // Best-effort cleanup of the correlation map. Not load-bearing for routing
    // (which is verification-based) but keeps the map bounded — the #17
    // concurrent-same-page case is handled by verification, not by map state.
    PENDING_UPDATES.write().remove(&(prefix, page_id));
}

/// After receiving a signed config, update local state and send to network.
/// See `handle_signed_page` for why routing is via signature verification.
fn handle_signed_config(signed_config: delta_core::SignedConfig) {
    let Some((prefix, contract_key)) = find_owner_for_signed_config(&signed_config) else {
        log("Delta: signed config doesn't verify against any known owner — dropping");
        return;
    };

    {
        let mut sites = state::SITES.write();
        if let Some(site) = sites.get_mut(&prefix) {
            if site.state.config != signed_config {
                site.state.config = signed_config.clone();
                site.name = signed_config.config.name.clone();
            }
        }
    }

    let delta = delta_core::SiteStateDelta {
        config: Some(signed_config),
        page_updates: BTreeMap::new(),
        page_deletions: Vec::new(),
    };
    super::operations::update_site(&contract_key, &delta);
    backup_site(&prefix);

    // Best-effort cleanup of the correlation slot.
    PENDING_CONFIG.write().take();
}

/// Find the (prefix, contract_key) for a signed config by checking
/// its signature against every known owner.
fn find_owner_for_signed_config(
    signed: &delta_core::SignedConfig,
) -> Option<(String, ContractKey)> {
    let sites = state::SITES.read();
    sites.iter().find_map(|(prefix, site)| {
        if site.second.is_none() && signed.verify(&site.state.owner).is_ok() {
            site.contract_key.map(|ck| (prefix.clone(), ck))
        } else {
            None
        }
    })
}

/// After receiving a signed deletion, update local state and send to network.
/// See `handle_signed_page` for why routing is via signature verification.
fn handle_signed_deletion(deletion: delta_core::SignedPageDeletion) {
    let page_id = deletion.page_id;
    log(&format!(
        "Delta: handling signed deletion for page {page_id}"
    ));

    let Some((prefix, contract_key)) = find_owner_for_signed_deletion(&deletion) else {
        log(&format!(
            "Delta: signed deletion for {page_id} doesn't verify against any known owner — dropping"
        ));
        return;
    };

    {
        let mut sites = state::SITES.write();
        if let Some(site) = sites.get_mut(&prefix) {
            let removed = site.state.pages.remove(&page_id);
            // Without this, moving the site would bring the page back.
            let kept = site.state.deleted_pages.entry(page_id);
            kept.or_insert_with(|| deletion.clone());
            if removed.is_none() {
                log(&format!(
                    "Delta: page {page_id} not in local state for {prefix} — nothing to remove"
                ));
            }
        }
    }

    log(&format!(
        "Delta: sending deletion UPDATE to network for page {page_id}"
    ));
    let delta = delta_core::SiteStateDelta {
        config: None,
        page_updates: BTreeMap::new(),
        page_deletions: vec![deletion],
    };
    super::operations::update_site(&contract_key, &delta);
    backup_site(&prefix);

    PENDING_UPDATES.write().remove(&(prefix, page_id));
}

/// Find the (prefix, contract_key) for a signed page by checking its
/// signature against every known owner. The owner who signed it will
/// be the only one whose `Page::verify` succeeds.
fn find_owner_for_signed_page(
    page: &delta_core::Page,
    page_id: PageId,
) -> Option<(String, ContractKey)> {
    let sites = state::SITES.read();
    sites.iter().find_map(|(prefix, site)| {
        if site.second.is_none() && page.verify(page_id, &site.state.owner).is_ok() {
            site.contract_key.map(|ck| (prefix.clone(), ck))
        } else {
            None
        }
    })
}

/// Find the (prefix, contract_key) for a signed deletion. Same
/// principle as `find_owner_for_signed_page` — only the owner who
/// signed the deletion will verify it.
fn find_owner_for_signed_deletion(
    deletion: &delta_core::SignedPageDeletion,
) -> Option<(String, ContractKey)> {
    let sites = state::SITES.read();
    sites.iter().find_map(|(prefix, site)| {
        if site.second.is_none() && deletion.verify(&site.state.owner).is_ok() {
            site.contract_key.map(|ck| (prefix.clone(), ck))
        } else {
            None
        }
    })
}

/// Public wrapper so export_key module can send signing-related delegate requests.
pub fn send_delegate_request_pub(request: &delta_core::DelegateRequest) {
    send_signing_request(request);
}

/// Whether the current delegate has a signing key for any site.
pub fn has_current_key() -> bool {
    !CURRENT_KEY_PREFIXES.read().is_empty() || *HAS_CURRENT_LEGACY_KEY.read()
}

/// Send a request to the current delegate.
fn send_delegate_request(request: &delta_core::DelegateRequest) {
    send_to_delegate_key(request, current_delegate_key());
}

/// Extract the prefix from a signing-related delegate request, so
/// `send_signing_request` can report whether the current delegate has
/// confirmed this site's key yet (diagnostic only; routing is unconditional).
fn request_prefix(request: &delta_core::DelegateRequest) -> Option<&str> {
    match request {
        delta_core::DelegateRequest::SignPage { prefix, .. }
        | delta_core::DelegateRequest::SignPageDeletion { prefix, .. }
        | delta_core::DelegateRequest::SignConfig { prefix, .. } => prefix.as_deref(),
        delta_core::DelegateRequest::GetSigningKeyForPrefix { prefix } => Some(prefix.as_str()),
        _ => None,
    }
}

/// The delegate a signing request is routed to. ALWAYS the current delegate,
/// regardless of `current_has_key` — signing is NEVER routed to a legacy
/// delegate.
///
/// A legacy delegate that lacks THIS prefix's per-prefix key falls back to its
/// legacy single slot (a DIFFERENT site's key) and would sign this site's
/// content with the wrong key, which then verifies against — and corrupts — an
/// unrelated site (cross-site mis-sign). The per-prefix key EXPORT migration
/// (`migrate_per_prefix_signing_key`) copies each owned prefix's key onto the
/// current delegate, so signing on the current delegate is the correct path.
/// If the key isn't there yet (the brief post-upgrade window before the export
/// migration completes, or the deferred V6/V7 cohort — see freenet/delta#35),
/// the current delegate returns a clean "no signing key stored" error and the
/// sign fails transiently rather than corrupting another site; it self-resolves
/// once the export migration confirms the key (runs at startup and re-probes on
/// each KnownSites response). This is exactly main's safe "fail, don't corrupt"
/// behavior. `current_has_key` is accepted so the invariant "even a
/// not-yet-migrated site routes to current, never legacy" is unit-testable.
fn signing_target(_current_has_key: bool) -> DelegateKey {
    current_delegate_key()
}

/// Send a signing request. ALWAYS to the current delegate — never a legacy
/// delegate (see `signing_target` for the anti-cross-site-corruption rationale).
fn send_signing_request(request: &delta_core::DelegateRequest) {
    let prefix = request_prefix(request);
    let current_has_key = match prefix {
        Some(p) => CURRENT_KEY_PREFIXES.read().contains(&p.to_string()),
        None => *HAS_CURRENT_LEGACY_KEY.read(),
    };
    if !current_has_key {
        // Not-yet-migrated (post-upgrade window) or the deferred V6/V7 cohort:
        // the current delegate may not hold the key yet, so this sign may fail
        // transiently and self-resolve once the export migration confirms it.
        // We still route to the CURRENT delegate — never to a legacy delegate.
        log(
            "Delta: signing on current delegate before its key is confirmed; \
             may fail transiently until per-prefix key migration completes",
        );
    }
    send_to_delegate_key(request, signing_target(current_has_key));
}

/// Carry predecessor delegates' secrets forward onto the current delegate, via
/// `freenet-migrate`'s delegate half.
///
/// Runs once the current delegate has answered, alongside the hand-rolled sweep
/// in [`fire_legacy_migration`] rather than replacing it yet. That staging is
/// deliberate and mirrors how Delta adopted the CONTRACT half (see the driver
/// header in `super::operations`): the library owns the walk order, marker
/// bookkeeping, never-clobber writes and per-predecessor classification, while
/// the existing sweep continues to own the UI-state restoration it also does
/// (site list reconciliation, contract GETs, hash-route replay) — which is not
/// what the library migrates. Both paths are idempotent and never-clobber, so
/// running both is safe; retiring the hand-rolled secret probing is a follow-up
/// once this is field-validated.
pub fn start_delegate_secret_migration() {
    #[cfg(target_arch = "wasm32")]
    {
        use super::delegate_migration as migration;

        if LEGACY_DELEGATES.is_empty() {
            return;
        }
        // Once per page load (or retry after mid-walk disconnect). See
        // `SECRET_MIGRATION`: this call site is re-entered by the migration's
        // own GetKnownSites reply, so without the latch each run spawns
        // another, unbounded in the iframe.
        let generation = current_secret_migration_generation();
        if !SECRET_MIGRATION.try_begin(generation) {
            return;
        }
        let lineage = migration::delta_delegate_lineage(LEGACY_DELEGATES);
        let successor = current_delegate_key();
        // Seed the locally-known prefixes so a site whose key is stranded in a
        // predecessor is probed even when that predecessor's own known-sites
        // list is empty or unsupported.
        let known_prefixes: Vec<String> = state::SITES.read().keys().cloned().collect();
        let saves_before = *KNOWN_SITES_SAVES.peek();

        wasm_bindgen_futures::spawn_local(async move {
            let channel = migration::wasm_transport::WasmChannel::new(generation);
            let on_this_node = || {
                let observed = observed_legacy_generations_mask();
                let answered = |e: &&freenet_migrate::DelegateLineageEntry| {
                    observed & 1u64.checked_shl(e.generation).unwrap_or(0) != 0
                };
                lineage.iter().filter(answered).cloned().collect::<Vec<_>>()
            };
            let mut markers = migration::TellDone {
                markers: migration::wasm_transport::BrowserMarkers,
                done: |done: &DelegateKey| {
                    let only = legacy_generation_of(done).map(|g| g as u32);
                    let clear = clear_old_copies(generation, on_this_node(), only);
                    wasm_bindgen_futures::spawn_local(clear);
                },
            };
            let report = migration::run_delegate_migration(
                &channel,
                &mut markers,
                successor.clone(),
                &lineage,
                known_prefixes,
            )
            .await;

            // Before the generation check: if a disconnect cut the walk short,
            // the save stays pending and the reconnect's load finishes it.
            resave_known_sites_if_saved_since(saves_before);

            // Again for every one that the node has, because the walk may have
            // failed on some. Clearing what is cleared changes nothing.
            clear_old_copies(generation, on_this_node(), None).await;

            // Only seal Completed when:
            // 1. No disconnect interrupted this generation;
            // 2. The report contains no retryable predecessor or writer faults
            //    (`report_may_seal_page_load`);
            // 3. The WebSocket is still `Connected` AND a live post-walk ping
            //    to the current delegate succeeds (proving the socket was not
            //    half-open or suspended while every predecessor timed out).
            if !secret_migration_generation_is_current(generation) {
                log(
                    "Delta: delegate secret migration interrupted by disconnect; \
                     will retry on reconnect",
                );
                return;
            }
            if migration::report_may_seal_page_load(&report, observed_legacy_generations_mask())
                && matches!(
                    &*super::connection::CONNECTION_STATUS.read(),
                    super::connection::ConnectionStatus::Connected
                )
            {
                use migration::DeltaDelegateChannel;
                let live = matches!(
                    channel
                        .request(&successor, delta_core::DelegateRequest::GetPublicKey)
                        .await,
                    Ok(Some(_))
                );
                if live
                    && secret_migration_generation_is_current(generation)
                    && matches!(
                        &*super::connection::CONNECTION_STATUS.read(),
                        super::connection::ConnectionStatus::Connected
                    )
                {
                    SECRET_MIGRATION.mark_completed(generation);
                }
            }

            // `imported_total()` under-reports and can read zero for a migration
            // that recovered everything (freenet-migrate#16), so it is NOT
            // rendered as "recovered N secrets". Log the classification instead.
            log(&format!(
                "Delta: delegate secret migration finished — complete={}, retry_may_help={}, \
                 predecessors={}",
                report.is_complete(),
                report.retry_may_help(),
                report.predecessors.len()
            ));
            if report.any_unresponsive() {
                // The freenet/river#204 gate: some predecessor could not be
                // reached, so its data may exist and simply could not be
                // migrated. Never treat this as a clean fresh install.
                log(
                    "Delta: some predecessor delegates did not respond; their data may exist \
                     but could not be migrated automatically",
                );
            }
        });
    }
}

/// Clear earlier delegates that the walk is through with, so that it and the
/// sweep have read their site lists. If the page is closed or the connection
/// drops before the end, the next walk leads here again.
#[cfg(target_arch = "wasm32")]
async fn clear_old_copies(
    generation: u64,
    earlier: Vec<freenet_migrate::DelegateLineageEntry>,
    only: Option<u32>,
) {
    let channel = super::delegate_migration::wasm_transport::WasmChannel::new(generation);
    let mut sites: Vec<String> = state::SITES.peek().keys().cloned().collect();
    sites.extend(state::REMOVED_PREFIXES.peek().iter().cloned());
    let current = current_delegate_key();
    for left in
        super::old_copies::clear_old_copies(&channel, &current, &earlier, only, &sites).await
    {
        log(&format!("Delta: not cleared in delegate {left}"));
    }
}

fn send_to_delegate_key(request: &delta_core::DelegateRequest, delegate_key: DelegateKey) {
    super::delegate_migration::wasm_transport::send(&delegate_key, request);
}

/// The sending half of `wasm_transport::send`, which every request to a delegate
/// goes through. `on_send_failure` ends the wait for the reply at once, so that
/// send failures never decay into `Unresponsive { error: None }`.
pub fn send_to_delegate_key_pub(
    request: &delta_core::DelegateRequest,
    delegate_key: DelegateKey,
    on_send_failure: impl FnOnce() + 'static,
) {
    #[cfg(target_arch = "wasm32")]
    {
        let mut payload = Vec::new();
        if into_writer(request, &mut payload).is_err() {
            on_send_failure();
            return;
        }
        send_payload(payload, delegate_key, Some(Box::new(on_send_failure)));
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        #[cfg(test)]
        SENT_REQUESTS.with(|sent| {
            sent.borrow_mut()
                .push((delegate_key.clone(), request.clone()))
        });
        let _ = (request, delegate_key, on_send_failure);
    }
}

/// Send a request about a second-format site to the current delegate.
pub fn send_site_request(request: &SiteRequest) {
    let mut payload = Vec::new();
    if into_writer(request, &mut payload).is_ok() {
        send_payload(payload, current_delegate_key(), None);
    }
}

fn send_payload(
    payload: Vec<u8>,
    delegate_key: DelegateKey,
    on_send_failure: Option<Box<dyn FnOnce()>>,
) {
    #[cfg(target_arch = "wasm32")]
    {
        let app_msg = ApplicationMessage::new(payload).processed(false);

        let client_request =
            ClientRequest::DelegateOp(StdlibDelegateRequest::ApplicationMessages {
                key: delegate_key,
                params: Parameters::from(Vec::<u8>::new()),
                inbound: vec![InboundDelegateMsg::ApplicationMessage(app_msg)],
            });

        wasm_bindgen_futures::spawn_local(async move {
            let mut api = super::connection::WEB_API.write();
            if let Some(web_api) = api.as_mut() {
                if let Err(e) = web_api.send(client_request).await {
                    log(&format!("Delta: delegate request failed: {e:?}"));
                    if let Some(on_fail) = on_send_failure {
                        on_fail();
                    }
                }
            } else if let Some(on_fail) = on_send_failure {
                on_fail();
            }
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (payload, delegate_key, on_send_failure);
    }
}

#[cfg(test)]
thread_local! {
    /// What [`send_to_delegate_key_pub`] would have sent, so native tests can play
    /// the delegate. Each test runs on its own thread.
    pub(super) static SENT_REQUESTS: std::cell::RefCell<Vec<(DelegateKey, delta_core::DelegateRequest)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Restore known sites from delegate-persisted records.
/// For each site, creates a placeholder entry and sends GET+SUBSCRIBE.
fn restore_known_sites(records: Vec<delta_core::KnownSiteRecord>) {
    for record in records {
        // Tombstones must be partitioned out before this call — seeing one
        // here means a new caller bypassed the partition in
        // handle_delegate_response and we're about to resurrect a removed
        // site. Fail loudly in debug builds and skip in release.
        debug_assert!(
            !record.is_tombstone(),
            "tombstone reached restore_known_sites — partition is broken"
        );
        if record.is_tombstone() {
            continue;
        }
        let prefix = record.prefix.clone();

        // Don't restore sites the user explicitly removed
        if state::REMOVED_PREFIXES.read().contains(&prefix) {
            continue;
        }

        // Bug 2 fix: for owned sites, rescue the per-site signing key from
        // legacy delegates. Runs even if the site is already loaded (the
        // site can be restored while its key is still stranded in a legacy
        // delegate after a delegate WASM upgrade). Deduplicated per session.
        // The secret migration alone brings second-format keys, because only it
        // checks which site they belong to.
        let second_format = super::second_format::address(&prefix).is_some();
        let moved_to = super::second_format::recorded_move(&record);
        if !second_format
            && delta_core::is_site_owned(record.is_owner, &prefix, &OWNER_PREFIXES.read())
        {
            migrate_per_prefix_signing_key(&prefix);
        }

        // Skip if already loaded (e.g. from hash route), but still fix owner role.
        // Check before writing: every save brings a reply through here, and a
        // `write()` that changes nothing still wakes every subscriber (#69).
        let loaded_role = state::SITES.read().get(&prefix).map(|s| s.role.clone());
        if let Some(loaded_role) = loaded_role {
            if loaded_role != state::SiteRole::Owner
                && delta_core::is_site_owned(record.is_owner, &prefix, &OWNER_PREFIXES.read())
            {
                if let Some(site) = state::SITES.write().get_mut(&prefix) {
                    site.role = state::SiteRole::Owner;
                }
                became_owner(&prefix);
            }
            // Another tab may have recorded a move.
            let known = state::SITES.read().get(&prefix).map(|s| s.moved_to.clone());
            let moved_to = moved_to.filter(|new| !super::moving::is_refused(&prefix, new));
            if moved_to.is_some() && known == Some(None) {
                if let Some(site) = state::SITES.write().get_mut(&prefix) {
                    site.moved_to = moved_to;
                }
            }
            continue;
        }

        // Check if PublicKey already confirmed ownership (may arrive before KnownSites)
        let is_owner = delta_core::is_site_owned(record.is_owner, &prefix, &OWNER_PREFIXES.read());
        let role = if is_owner {
            state::SiteRole::Owner
        } else {
            state::SiteRole::Visitor
        };

        let new_contract_key = state::contract_key_from_prefix(&prefix);

        let new_key_b58 = new_contract_key.encoded_contract_id();
        let old_key_b58 = match moved_to {
            // The record holds the new address instead, and the move already
            // looked for the site at every earlier key.
            Some(_) => Some(new_key_b58.clone()),
            None => record.contract_key_b58.clone(),
        };
        let stored_key_is_stale = old_key_b58.as_ref().is_some_and(|old| *old != new_key_b58);

        if stored_key_is_stale {
            log(&format!(
                "Delta: contract WASM upgrade detected for site {prefix}, migrating state"
            ));
        }

        let site = state::KnownSite {
            name: record.name,
            prefix: prefix.clone(),
            role,
            state: delta_core::SiteState::default(),
            owner_pubkey: [0u8; 32],
            contract_key: Some(new_contract_key),
            second: second_format.then(Default::default),
            moved_to,
        };

        state::SITES.with_mut(|sites| {
            sites.insert(prefix.clone(), site);
        });

        if second_format {
            super::operations::get_site(&new_contract_key);
            request_site_state_backup(&prefix);
            continue;
        }

        // Enter the initial-capture window for this prefix. Incoming state
        // responses are reconciled via a tombstone-aware merge
        // (`handle_site_state` / `reconcile_into`), so every candidate
        // generation contributes and none can clobber newer data or resurrect
        // a deletion — arrival order no longer matters.
        super::operations::mark_prefix_migrating(&prefix);

        // Always GET the current contract key.
        super::operations::get_site(&new_contract_key);

        // If the delegate persisted a stale `contract_key_b58`, probe
        // that specific key in addition to the generic legacy-hash
        // sweep: the user's state most likely lives there.
        if stored_key_is_stale {
            if let Some(old_b58) = old_key_b58.as_deref() {
                super::operations::get_for_migration(old_b58, &prefix);
            }
        }

        // Fire the generic legacy-hash sweep when the stored contract key
        // is absent or demonstrably stale (state could live under any past
        // generation). Otherwise, for OWNED sites only, fire a single
        // self-heal probe of the NEWEST legacy generation.
        //
        // The self-heal probe is Bug 1's fix for ALREADY-corrupted users: a
        // prior broken migration can leave the real current content stranded
        // under the immediately-preceding contract generation while the
        // delegate-stored key already points at the current WASM (so the
        // stale-key sweep never fires and the current key holds an older
        // generation). Re-probing the newest legacy generation, plus the
        // tombstone-aware merge in `handle_site_state`, lets them recover on
        // reload. Bounds (SHOULD-FIX write-amplification):
        //   * OWNED-only: content corruption is an owner's edit/delete history;
        //     a visitor just reads the current key, so re-probing for them is
        //     pointless read-amplification.
        //   * The merge never PUTs a dominated generation forward (an already-
        //     fresh current key yields no change -> no write), so the residual
        //     cost is a single extra GET per owned site per load, not the N×M
        //     sweep and not a write.
        if old_key_b58.is_none() || stored_key_is_stale {
            super::operations::fire_legacy_contract_migrations(&prefix, &new_key_b58);
        } else if is_owner {
            super::operations::fire_newest_legacy_contract_migration(&prefix, &new_key_b58);
        }
    }

    // Replay any pending hash navigation (from deep link)
    // This runs AFTER known sites are restored, so the site might already be known
    crate::components::replay_pending_hash();

    // Select the first site if none selected (and no pending hash handled it)
    #[cfg(target_arch = "wasm32")]
    if state::CURRENT_SITE.read().is_none() {
        wasm_bindgen_futures::spawn_local(async move {
            // The link may have opened a site that was not in the list. Its
            // selection runs just before this.
            if state::CURRENT_SITE.peek().is_some() {
                return;
            }
            if let Some(prefix) = state::first_listed_site() {
                state::select_site(&prefix);
            }
        });
    }
}

/// Attempt to migrate data from legacy delegate versions.
/// Sends separate requests (GetPublicKey, GetKnownSites, GetSigningKey) to each
/// legacy delegate, skipping any request that generation's WASM cannot
/// deserialize (see [`legacy_sweep_plan`]): such a request could only fail,
/// and each failure is an ERROR line in the gateway log (freenet/delta#112).
fn fire_legacy_migration() {
    if LEGACY_DELEGATES.is_empty() {
        return;
    }
    let generation = current_discovery_generation();
    if !LEGACY_SWEEP.try_begin(generation) {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    let _ = generation;
    #[cfg(target_arch = "wasm32")]
    {
        // If a long (>90 s) startup outage tripped the page-load fallback
        // before the first `KnownSites` arrived, reopen discovery so the user
        // sees "Looking for your sites" rather than bare "Welcome to Delta"
        // while this first legacy sweep runs (#53), and pair reopening with a
        // fresh fallback deadline so a non-disconnect send failure can never
        // strand the spinner (`state.rs`).
        if state::SITES.read().is_empty()
            && *state::SITE_DISCOVERY.read() == state::SiteDiscovery::Settled
        {
            state::reopen_site_discovery();
            arm_discovery_fallback();
        }
        log(&format!(
            "Delta: attempting migration from {} legacy delegate(s)",
            LEGACY_DELEGATES.len()
        ));

        // NOTE: the send order here is NOT cosmetic, despite looking it.
        // Every probe is dispatched concurrently, so reordering buys no
        // measurable time — but with an empty current delegate the FIRST
        // non-empty legacy reply latches `CURRENT_SITES_LOADED` and calls
        // `save_known_sites()`, after which `skip_older_legacy` discards every
        // generation before V11, and no more removals are taken from any. Send
        // order therefore decides which generation's view is persisted, so
        // `legacy_sweep_plan` has the newest first: its list is the one the user
        // last saw, and V12's removals arrive before V11's list. A site
        // that was removed under V12 can still come back if replies overtake
        // each other, or if the current delegate had a list before it took over
        // that removal. The user can remove it again.
        for (idx, legacy_delegate_key, req) in legacy_sweep_plan() {
            let mut payload = Vec::new();
            if into_writer(&req, &mut payload).is_err() {
                LEGACY_SWEEP.record_send_failure(generation);
                continue;
            }

            super::delegate_migration::wasm_transport::expect(&legacy_delegate_key, &req);
            let app_msg = ApplicationMessage::new(payload).processed(false);
            let client_request =
                ClientRequest::DelegateOp(StdlibDelegateRequest::ApplicationMessages {
                    key: legacy_delegate_key,
                    params: Parameters::from(Vec::<u8>::new()),
                    inbound: vec![InboundDelegateMsg::ApplicationMessage(app_msg)],
                });

            wasm_bindgen_futures::spawn_local(async move {
                let mut api = super::connection::WEB_API.write();
                if let Some(web_api) = api.as_mut() {
                    match web_api.send(client_request).await {
                        Ok(_) => log(&format!("Delta: legacy migration request #{idx} sent")),
                        Err(e) => {
                            log(&format!(
                                "Delta: legacy migration request #{idx} failed to send: {e:?}"
                            ));
                            LEGACY_SWEEP.record_send_failure(generation);
                        }
                    }
                } else {
                    LEGACY_SWEEP.record_send_failure(generation);
                }
            });
        }
    }
}

/// The delegate request that rescues an owned site's per-SITE signing key
/// from a legacy delegate. Pure so the "migration actually asks for the
/// per-prefix key" invariant is unit-testable.
///
/// Bug 2 was that the legacy-migration path only ever sent prefix-BLIND
/// `GetPublicKey` / `GetSigningKey`, which read the legacy single-key slot
/// (`delta:signing_key`) and never a per-prefix key
/// (`delta:signing_key:{prefix}`). Sites created under delegate V6+
/// (~2026-04-09+) store their key per-prefix only, so their key was never
/// migrated after a delegate WASM upgrade and `SignPage` failed with "no
/// signing key stored".
fn per_prefix_key_migration_request(prefix: &str) -> delta_core::DelegateRequest {
    delta_core::DelegateRequest::GetSigningKeyForPrefix {
        prefix: prefix.to_string(),
    }
}

/// Rescue / confirm an owned site's per-site signing key (Bug 2).
///
/// Sends `GetSigningKeyForPrefix{prefix}` to the CURRENT delegate AND to every
/// legacy delegate:
///
///   * CURRENT delegate — if it already holds the key (a normal user, or a
///     prior session that migrated it), the `SigningKey` response re-stores it
///     and marks the prefix confirmed in `CURRENT_KEY_PREFIXES`. This is the
///     RELIABLE "current has the key" signal that replaced the old, unreliable
///     "populate from `is_owner`" optimism.
///   * LEGACY delegates — a V8+ delegate holding the key returns it so we
///     migrate it forward. V1–V7 delegates predate `GetSigningKeyForPrefix`
///     and can't deserialize it, so they are not sent it (freenet/delta#112).
///     A key stranded ONLY in a V6/V7 delegate is therefore not recovered
///     here; that narrow cohort is deferred to freenet/delta#35 (a
///     properly-designed, no-broadcast recovery). We never route signing to a
///     legacy delegate — see `signing_target`.
///
/// Guarded on `CURRENT_KEY_PREFIXES` rather than a fire-once flag: we keep
/// probing across successive `KnownSites` responses until the key is confirmed
/// in the current delegate, so a transient first-probe failure self-corrects
/// (SHOULD-FIX: no mark-before-probe dead-end). Once confirmed we stop.
fn migrate_per_prefix_signing_key(prefix: &str) {
    if CURRENT_KEY_PREFIXES.read().contains(&prefix.to_string()) {
        return;
    }
    let request = per_prefix_key_migration_request(prefix);
    // Probe the current delegate (confirmation).
    send_delegate_request(&request);
    // Probe every legacy delegate that understands it (V8+ recovery).
    let mut probed = 0;
    for legacy_delegate_key in legacy_targets(&request) {
        send_to_delegate_key(&request, legacy_delegate_key);
        probed += 1;
    }
    log(&format!(
        "Delta: probing current + {probed} legacy delegate(s) for the per-site signing key of {prefix}"
    ));
}

thread_local! {
    /// Sites whose latest change is not known to be in the delegate's copy, and
    /// how often that copy has been written since.
    pub(super) static UNSAVED: std::cell::RefCell<BTreeMap<String, u8>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

/// Two tabs that disagree could otherwise write in turn forever.
const MAX_WRITES: u8 = 3;

/// Bring the delegate's copy of a site up to date. Call it after every change,
/// also one that the network will echo: the echo then changes nothing here.
///
/// The delegate's copy is read first, and [`save_backup`] merges it in before
/// it is written: another tab, or this one before a reload, may have put edits
/// there that nothing else has. It is then read again, until it is the same as
/// what this tab has.
pub fn backup_site(prefix: &str) {
    UNSAVED.with_borrow_mut(|unsaved| unsaved.insert(prefix.into(), 0));
    read_site_backup(prefix);
}

/// Write the delegate's copy, unless it is `stored` already. `stored` is empty
/// if the delegate has none.
pub(super) fn save_backup(prefix: &str, stored: &[u8]) {
    let Some(writes) = UNSAVED.with_borrow(|unsaved| unsaved.get(prefix).copied()) else {
        return;
    };
    let bytes = match super::second_format::get(prefix) {
        Some(second) => second.signed.is_some().then(|| to_cbor(&second)).flatten(),
        None => {
            let sites = state::SITES.read();
            let site = sites.get(prefix);
            site.and_then(|site| to_cbor(&signed_backup(prefix, stored, &site.state)?))
        }
    };
    match bytes {
        Some(bytes) if bytes != stored => {
            if writes < MAX_WRITES {
                UNSAVED.with_borrow_mut(|unsaved| unsaved.insert(prefix.into(), writes + 1));
                store_site_backup(prefix, bytes);
                read_site_backup(prefix);
            }
        }
        _ => {
            UNSAVED.with_borrow_mut(|unsaved| unsaved.remove(prefix));
        }
    }
}

/// Whether the delegate's copy may lack a change that this tab has.
pub(super) fn is_unsaved(prefix: &str) -> bool {
    UNSAVED.with_borrow(|unsaved| unsaved.contains_key(prefix))
}

/// Go on with the backups that a lost connection interrupted.
pub(super) fn resume_backups() {
    let unsaved = UNSAVED.with_borrow_mut(|unsaved| {
        unsaved.values_mut().for_each(|writes| *writes = 0);
        unsaved.keys().cloned().collect::<Vec<_>>()
    });
    unsaved.iter().for_each(|prefix| read_site_backup(prefix));
}

fn to_cbor(value: &impl serde::Serialize) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    into_writer(value, &mut bytes).ok()?;
    Some(bytes)
}

/// The backup to store for a first-format site: what is signed in the `stored`
/// one and in `shown`, merged. `None` if there is nothing valid to store.
///
/// The components show an edit before it is signed, and one page or config
/// without a valid signature would make the whole backup useless. Until the
/// signature is there, the backup keeps the version that it has.
fn signed_backup(
    prefix: &str,
    stored: &[u8],
    shown: &delta_core::SiteState,
) -> Option<delta_core::SiteState> {
    let params = delta_core::SiteParameters {
        prefix: prefix.to_string(),
    };
    let signed = |mut state: delta_core::SiteState| {
        let owner = state.owner;
        state.pages.retain(|id, p| p.verify(*id, &owner).is_ok());
        state
            .deleted_pages
            .retain(|id, d| d.page_id == *id && d.verify(&owner).is_ok());
        params.matches_owner(&owner).then_some(state)
    };
    let mut shown = signed(shown.clone())?;
    let stored = super::operations::decode_site_state(stored);
    let stored = stored.ok().and_then(signed);
    let mut backup = stored.unwrap_or_else(|| shown.clone());
    if shown.config.verify(&shown.owner).is_err() {
        shown.config = backup.config.clone();
    }
    if backup.config.verify(&backup.owner).is_err() {
        backup.config = shown.config.clone();
    }
    super::operations::reconcile_into(&mut backup, &shown);
    backup.verify(&params).is_ok().then_some(backup)
}

/// How the delegate says that it has no backup, followed by the site.
const ERR_NO_BACKUP: &str = "no backed-up state for site ";

/// Ask the current delegate for its copy of a site.
pub fn read_site_backup(prefix: &str) {
    send_delegate_request(&delta_core::DelegateRequest::GetSiteState {
        prefix: prefix.to_string(),
    });
}

/// Store a backup that is already serialized. The delegate does not read it.
pub fn store_site_backup(prefix: &str, state_bytes: Vec<u8>) {
    let request = delta_core::DelegateRequest::StoreSiteState {
        prefix: prefix.to_string(),
        state_bytes,
    };
    send_delegate_request(&request);
}

thread_local! {
    static AWAITED_BACKUPS: std::cell::RefCell<Vec<AwaitedBackup>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// The backup, or `None` if the delegate has none.
type AwaitedBackup = (String, futures_channel::oneshot::Sender<Option<Vec<u8>>>);

fn backup_arrived(prefix: &str, state_bytes: Option<&[u8]>) {
    AWAITED_BACKUPS.with_borrow_mut(|awaited| {
        for (_, tx) in awaited.extract_if(.., |(p, _)| p == prefix) {
            let _ = tx.send(state_bytes.map(<[u8]>::to_vec));
        }
    });
}

/// The current delegate's copy of a first-format site, if it has one.
pub async fn fetch_site_backup(prefix: &str) -> Result<Option<delta_core::SiteState>, String> {
    let (tx, rx) = futures_channel::oneshot::channel();
    AWAITED_BACKUPS.with_borrow_mut(|awaited| awaited.push((prefix.to_string(), tx)));
    read_site_backup(prefix);
    #[cfg(test)]
    super::second_format::tests::play_delegate();
    let bytes = super::second_format::node::answer(rx, 10).await;
    AWAITED_BACKUPS.with_borrow_mut(|awaited| awaited.retain(|(_, tx)| !tx.is_canceled()));
    Ok(bytes?.and_then(|bytes| super::operations::decode_site_state(&bytes).ok()))
}

/// Request a site's backed-up state from the delegate.
pub fn request_site_state_backup(prefix: &str) {
    let request = delta_core::DelegateRequest::GetSiteState {
        prefix: prefix.to_string(),
    };
    // Try the current delegate first.
    send_delegate_request(&request);
    // Also try every legacy delegate that has site-state backups (V5+) --
    // the backup may be stranded under an old delegate key if the user
    // upgraded without the state being migrated to the current delegate yet.
    // V1–V4 never stored one and cannot deserialize the request.
    #[cfg(target_arch = "wasm32")]
    {
        for legacy_delegate_key in legacy_targets(&request) {
            send_to_delegate_key(&request, legacy_delegate_key);
        }
    }
}

/// Handle a restored site state from delegate backup -- PUT it to the network.
fn handle_restored_site_state(prefix: &str, state_bytes: &[u8]) {
    let mut backup = match super::operations::decode_site_state(state_bytes) {
        Ok(s) => s,
        Err(e) => {
            log(&format!(
                "Delta: failed to deserialize backed-up state for {prefix}: {e}"
            ));
            return;
        }
    };

    let shown = state::SITES.peek().get(prefix).map(|s| s.state.clone());
    let Some(mut merged) = shown else {
        return;
    };
    // A page that waits for a signature but is not shown is being deleted. It
    // has no tombstone yet, so the merge would bring it back.
    let pending = PENDING_UPDATES.peek();
    backup.pages.retain(|id, _| {
        merged.pages.contains_key(id) || !pending.contains_key(&(prefix.to_string(), *id))
    });
    drop(pending);

    // Tombstone-aware merge (see `reconcile_into`): the backup contributes
    // only genuinely-new data and can never resurrect a page the live
    // state has since deleted, nor clobber a newer generation we already
    // captured from the network — regardless of arrival order. Every edit
    // reads the backup, so `SITES` is only written if there is something new.
    if !super::operations::reconcile_into(&mut merged, &backup) {
        return;
    }
    log(&format!(
        "Delta: reconciled site {prefix} from backup ({} pages)",
        merged.pages.len()
    ));
    state::SITES.with_mut(|sites| {
        if let Some(site) = sites.get_mut(prefix) {
            site.name = merged.config.config.name.clone();
            site.owner_pubkey = merged.owner.to_bytes();
            site.state = merged.clone();
        }
    });

    // Persist the merged state to the current delegate so it
    // survives future delegate WASM upgrades.
    backup_site(prefix);

    // PUT the reconciled state to the network to restore it, without edits
    // that are not signed yet: the contract would refuse all of it.
    let Some(signed) = signed_backup(prefix, state_bytes, &merged) else {
        return;
    };
    let params = delta_core::SiteParameters {
        prefix: prefix.to_string(),
    };
    super::operations::put_site(&params, &signed);

    // If a migration sweep for this prefix is still in flight, this
    // backup PUT already put `signed` on the network current key —
    // update its baseline so the sweep's finalize doesn't fire a second,
    // identical PUT of the same state.
    super::operations::note_forward_put_baseline(prefix, &signed);
}

fn log(msg: &str) {
    #[cfg(target_arch = "wasm32")]
    web_sys::console::log_1(&msg.into());
    #[cfg(not(target_arch = "wasm32"))]
    eprintln!("{msg}");
}

/// Decide which tombstones from a KnownSites response should actually be
/// applied to local state, given whether the response came from a legacy
/// delegate, whether the current delegate has already been loaded, and
/// which site prefixes are currently live in `SITES`.
///
/// Two rules:
///
/// 1. Once the current delegate has spoken (`current_sites_loaded`), legacy
///    tombstones are dropped. The current delegate is authoritative for the
///    removal set; a stale legacy tombstone must not override it.
///
/// 2. A tombstone whose prefix is currently live (explicitly re-added by
///    the user via `visit_site` / `create_new_site` / `import_site_key`) is
///    always dropped, regardless of source. Live intent beats a stale
///    removal record.
fn filter_applicable_tombstones(
    tombstones: &[delta_core::KnownSiteRecord],
    is_legacy: bool,
    current_sites_loaded: bool,
    live_prefixes: &std::collections::HashSet<&str>,
) -> Vec<delta_core::KnownSiteRecord> {
    tombstones
        .iter()
        .filter(|t| {
            if is_legacy && current_sites_loaded {
                return false;
            }
            if live_prefixes.contains(t.prefix.as_str()) {
                return false;
            }
            true
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn tomb(prefix: &str) -> delta_core::KnownSiteRecord {
        delta_core::KnownSiteRecord::tombstone(prefix)
    }

    /// The old stdlib `DEFAULT_CIPHER`/`DEFAULT_NONCE` were world-known
    /// constants. After the 0.8 bump we generate a per-install random value;
    /// pin that it is non-trivial (not all-zero) and actually random (two
    /// generations differ) so a regression can't silently re-introduce a
    /// world-known at-rest key.
    #[test]
    fn generate_cipher_material_is_random_and_nonzero() {
        let (c1, n1) = generate_cipher_material();
        let (c2, n2) = generate_cipher_material();
        assert_ne!(c1, [0u8; 32], "cipher must not be all-zero");
        assert_ne!(n1, [0u8; 24], "nonce must not be all-zero");
        assert_ne!(c1, c2, "two generations must differ (CSPRNG)");
        assert_ne!(n1, n2, "two generations must differ (CSPRNG)");
    }

    #[test]
    fn signing_never_routes_to_a_legacy_delegate() {
        // BLOCKER (review): a SignPage for a NOT-YET-MIGRATED owned site must
        // never route to a legacy delegate. A legacy delegate lacking this
        // prefix's per-prefix key would fall back to its legacy single slot
        // (another site's key) and sign this site's content with the wrong key
        // -> cross-site mis-sign. Signing always targets the CURRENT delegate;
        // if it lacks the key it fails safely instead of corrupting a site.
        let current = current_delegate_key();

        // Load-bearing case: current does NOT have the key yet (not migrated).
        assert_eq!(
            signing_target(false),
            current,
            "a not-yet-migrated site must still route to the current delegate"
        );
        // Steady state: current has the key.
        assert_eq!(signing_target(true), current);

        // And in NEITHER case does it route to any legacy delegate. If a future
        // change re-adds "route to legacy when the current key is missing",
        // signing_target(false) would return a legacy key and this fails.
        for (key_bytes, code_hash_bytes) in LEGACY_DELEGATES.iter() {
            let legacy = DelegateKey::new(*key_bytes, CodeHash::new(*code_hash_bytes));
            assert_ne!(
                signing_target(false),
                legacy,
                "signing must never route to a legacy delegate"
            );
            assert_ne!(signing_target(true), legacy);
        }
    }

    /// The legacy key at generation index `generation`, built straight from the
    /// table rather than through the helper under test.
    fn legacy_key_at(generation: usize) -> DelegateKey {
        let (key_bytes, code_hash_bytes) = LEGACY_DELEGATES[generation];
        DelegateKey::new(key_bytes, CodeHash::new(code_hash_bytes))
    }

    /// Generation indices (V1 = 0) of the delegates in `targets`.
    fn generations_of(targets: &[DelegateKey]) -> Vec<usize> {
        targets
            .iter()
            .map(|key| {
                (0..LEGACY_DELEGATES.len())
                    .find(|&i| legacy_key_at(i) == *key)
                    .expect("every target must be a legacy delegate")
            })
            .collect()
    }

    // Real registry indices: V3 = 2, V4 = 3, V5 = 4, V8 = 7. Pinned against
    // the WASM blobs by `generation_capabilities_match_the_registry`.
    const V3: usize = 2;
    const V4: usize = 3;
    const V5: usize = 4;
    const V8: usize = 7;

    fn site_state_request() -> delta_core::DelegateRequest {
        delta_core::DelegateRequest::GetSiteState {
            prefix: "abcdefghij".to_string(),
        }
    }

    /// freenet/delta#112: a V3 delegate answers `GetKnownSites`, which is how
    /// the per-prefix `GetSiteState` follow-up reached it — and V3 cannot
    /// deserialize `GetSiteState`. A V5+ responder must still be asked, since
    /// its backup may be the only remaining copy of the site.
    #[test]
    fn site_state_follow_up_goes_only_to_a_responder_that_has_backups() {
        let prefixes = vec!["abcdefghij".to_string(), "klmnopqrst".to_string()];
        assert!(
            site_state_follow_ups(&legacy_key_at(V3), &prefixes).is_empty(),
            "V3 has no GetSiteState; asking it only logs a gateway ERROR"
        );
        assert!(site_state_follow_ups(&legacy_key_at(V4), &prefixes).is_empty());
        for generation in V5..LEGACY_DELEGATES.len() {
            let asked: Vec<String> = site_state_follow_ups(&legacy_key_at(generation), &prefixes)
                .iter()
                .map(|req| format!("{req:?}"))
                .collect();
            assert_eq!(
                asked,
                vec![
                    format!(
                        "{:?}",
                        delta_core::DelegateRequest::GetSiteState {
                            prefix: prefixes[0].clone()
                        }
                    ),
                    format!(
                        "{:?}",
                        delta_core::DelegateRequest::GetSiteState {
                            prefix: prefixes[1].clone()
                        }
                    ),
                ],
                "generation {generation} holds state backups and must be asked for every prefix"
            );
        }
        // A responder that is not a known legacy generation keeps the old
        // behaviour: asked.
        assert_eq!(
            site_state_follow_ups(&current_delegate_key(), &prefixes).len(),
            2
        );
    }

    #[test]
    fn site_state_backup_fan_out_skips_generations_without_backups() {
        assert_eq!(
            generations_of(&legacy_targets(&site_state_request())),
            (V5..LEGACY_DELEGATES.len()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn per_prefix_key_fan_out_skips_generations_that_predate_it() {
        assert_eq!(
            generations_of(&legacy_targets(&per_prefix_key_migration_request(
                "abcdefghij"
            ))),
            (V8..LEGACY_DELEGATES.len()).collect::<Vec<_>>()
        );
    }

    /// The sweep sends each generation exactly the requests it can decode, and
    /// nothing it can decode is dropped (a dropped request is silently lost
    /// data). Also pins the load-bearing order: generation-major, newest first,
    /// `GetPublicKey` / `GetKnownSites` / `GetSigningKey`.
    #[test]
    fn legacy_sweep_sends_each_generation_only_what_it_understands() {
        let mut expected = Vec::new();
        for generation in (0..LEGACY_DELEGATES.len()).rev() {
            expected.push((generation, "GetPublicKey".to_string()));
            if generation >= V3 {
                expected.push((generation, "GetKnownSites".to_string()));
            }
            if generation >= V4 {
                expected.push((generation, "GetSigningKey".to_string()));
            }
        }
        let plan = legacy_sweep_plan();
        for (generation, key, _) in &plan {
            assert_eq!(*key, legacy_key_at(*generation));
        }
        let actual: Vec<_> = plan
            .into_iter()
            .map(|(g, _, req)| (g, format!("{req:?}")))
            .collect();
        assert_eq!(actual, expected);
    }

    /// The four legacy fan-outs above run only under `wasm32`, so no native
    /// test can drive them. This pins, by reading the source, that each one
    /// sends only what the gated helpers return, and that the legacy table is
    /// touched only by an allowlist of functions — so a new ungated loop over
    /// it (in any shape: `for .. in`, `0..len()`, `.iter().map(..)`) fails here
    /// and re-opening freenet/delta#112 needs a deliberate edit of this list. A
    /// source pin is the right tool because the call sites are unreachable
    /// natively; the helpers' behaviour is pinned by the tests above. Needles
    /// are built at runtime so this test cannot satisfy itself via
    /// `include_str!`. Scope: this file only. `LEGACY_DELEGATES` is `pub`, and
    /// the one other legacy sender (`delegate_migration.rs`, via
    /// `send_to_delegate_key_pub`) gates itself on the same table.
    #[test]
    fn every_legacy_fan_out_is_capability_gated() {
        let src = include_str!("delegate.rs");
        let production = &src[..src
            .find(&format!("{}{}", "#[cfg(test)]\nmod ", "tests"))
            .expect("test module marker")];
        let body_of = |sig: &str| -> &str {
            let rest = production
                .split(sig)
                .nth(1)
                .unwrap_or_else(|| panic!("{sig} must exist"));
            &rest[..rest.find("\n}\n").expect("brace-bounded body")]
        };
        let send = format!("{}{}", "send_to_delegate_", "key(");

        // Each fan-out sends exactly once, from a loop over the gated helper.
        let sweep = body_of("fn fire_legacy_migration()");
        assert!(sweep.contains(&format!("{}{}", "in legacy_sweep_", "plan()")));
        let gated_loop = format!(
            "{}{}",
            "for legacy_delegate_key in legacy_", "targets(&request)"
        );
        for sig in [
            "fn migrate_per_prefix_signing_key(",
            "pub fn request_site_state_backup(",
        ] {
            let body = body_of(sig);
            assert!(
                body.contains(&gated_loop),
                "{sig} must send via legacy_targets"
            );
            assert_eq!(
                body.matches(&send).count(),
                1,
                "{sig}: one legacy send only"
            );
        }
        assert!(production.contains(&format!(
            "{}{}",
            "for req in site_state_follow_", "ups(&responding_key, &legacy_prefixes)"
        )));
        assert_eq!(
            production
                .matches(&format!("{}{}", send, "&req, responding_key"))
                .count(),
            1,
            "the GetSiteState follow-up must be the only send to the responder"
        );

        // Every send in this file is accounted for: the four legacy fan-outs
        // above, `send_delegate_request` and `send_signing_request` (current
        // delegate only), and the definition. A new
        // send anywhere — say to `responding_key` with another request kind —
        // must come through here and be checked against the capability table.
        assert_eq!(
            production.matches(&send).count(),
            6,
            "a send to a delegate was added or removed; if it can reach a legacy \
             delegate, gate it through legacy_targets / delegate_understands"
        );

        // Only these functions may touch the legacy table or build a legacy
        // key. `fire_legacy_migration` may only check emptiness / log the count.
        let allowed = [
            "legacy_delegate_key",
            "legacy_generation_of",
            "legacy_targets",
            "legacy_sweep_plan",
            // The freenet-migrate walk, gated by `DeltaPredecessorIo`.
            "start_delegate_secret_migration",
        ];
        let table = format!("{}{}", "LEGACY_", "DELEGATES");
        let key_ctor = format!("{}{}", "legacy_delegate_", "key(");
        let mut current_fn = "";
        for line in production.lines() {
            let trimmed = line.trim_start();
            // Every column-0 line that opens an item resets the tracker, so a
            // `pub(crate) fn`, `async fn` or `const` cannot inherit the name of
            // an allowlisted function above it. A non-fn item gets no name and
            // is never allowed to touch the table.
            let opens_item = !line.is_empty()
                && !line.starts_with(char::is_whitespace)
                && !["}", ")", "]", "#[", "//"]
                    .iter()
                    .any(|p| line.starts_with(p));
            if opens_item {
                current_fn = match line.rfind("fn ") {
                    Some(at) => {
                        let rest = &line[at + 3..];
                        &rest[..rest.find(['(', '<']).unwrap_or(rest.len())]
                    }
                    None => "",
                };
            }
            if trimmed.starts_with("//") || !(line.contains(&table) || line.contains(&key_ctor)) {
                continue;
            }
            let ok = allowed.contains(&current_fn)
                || (current_fn == "fire_legacy_migration"
                    && (trimmed == format!("if {table}.is_empty() {{")
                        || trimmed == format!("{table}.len()")));
            assert!(
                ok,
                "`{}` in fn {current_fn}: send to legacy delegates through \
                 legacy_targets / legacy_sweep_plan / site_state_follow_ups",
                trimmed
            );
        }
    }

    /// The baked `LEGACY_DELEGATES` must match `legacy_delegates.toml`.
    ///
    /// This is the pin that actually catches the bug #52 turned out to be, and
    /// it is deliberately NOT a build-script assertion. **A build script's
    /// `assert!` only runs when the build script runs**, and in the stale case
    /// Cargo skips it precisely because it believes nothing changed — so an
    /// assertion inside `build.rs` is structurally incapable of catching a
    /// stale bake. It guards a different, rarer class (a malformed or absent
    /// file, where the script does run) and is kept for that.
    ///
    /// `include_str!` is recorded in rustc's own dep-info, independently of the
    /// build script's fingerprint, so this test's copy of the registry is
    /// always current while the constant is current only if the script really
    /// re-ran. That asymmetry IS the mechanism: it goes red on a stale bake and
    /// on an empty one.
    ///
    /// Two limitations, stated precisely because an earlier version of this
    /// comment understated the test's reach in its own favour:
    ///
    /// - A genuinely cold build always runs the build script, so this cannot
    ///   be stale there. That does NOT mean it is toothless in CI: `ci.yml`
    ///   caches `target` with `restore-keys: ${{ runner.os }}-cargo-`, so CI
    ///   runs are routinely warm and the pin does have teeth. Its power is
    ///   greatest on warm incremental builds — including the local
    ///   `cargo make publish-delta` against a warm `target/`, which is where
    ///   the bug actually bites.
    /// - It observes the HOST bake. `dx build --release` compiles for
    ///   wasm32-unknown-unknown, which has its own fingerprint and its own
    ///   `OUT_DIR`, so a host bake being fresh is strong evidence rather than
    ///   a direct check of the shipped artifact. Nothing here inspects the
    ///   published bundle.
    #[test]
    fn the_baked_delegate_registry_matches_the_file_on_disk() {
        let toml = include_str!("../../../legacy_delegates.toml");
        // Exact match on the trimmed line, so a commented-out `# [[entry]]`
        // is not counted.
        let declared = toml.lines().filter(|l| l.trim() == "[[entry]]").count();

        assert!(
            declared > 0,
            "legacy_delegates.toml declares no entries at all — this registry \
             is append-only and can never legitimately be empty"
        );
        assert_eq!(
            LEGACY_DELEGATES.len(),
            declared,
            "the baked-in migration table has {} entries but \
             legacy_delegates.toml declares {}. The bundle would ship a STALE \
             or EMPTY table, the startup sweep would not ask the delegate \
             holding a returning user's data, and every returning user would \
             land on an empty \"Welcome to Delta\". Re-run the build; if that \
             fixes it, ui/build.rs is missing its rerun-if-changed directive.",
            LEGACY_DELEGATES.len(),
            declared
        );
    }

    #[test]
    fn per_prefix_key_migration_asks_for_the_prefix_specific_key() {
        // Bug 2 regression guard. The migration MUST ask each legacy
        // delegate for the per-PREFIX signing key. The pre-fix path only
        // ever sent prefix-blind GetPublicKey / GetSigningKey, which read
        // `delta:signing_key` (the legacy single-key slot) and never
        // `delta:signing_key:{prefix}` — so keys for sites created under
        // delegate V6+ were never migrated and edits failed with "no
        // signing key stored". If this ever regresses to a prefix-blind
        // request, per-prefix keys silently stop migrating again.
        let req = per_prefix_key_migration_request("abcdef1234");
        match req {
            delta_core::DelegateRequest::GetSigningKeyForPrefix { prefix } => {
                assert_eq!(prefix, "abcdef1234");
            }
            other => {
                panic!("per-prefix key migration must send GetSigningKeyForPrefix, got {other:?}")
            }
        }
    }

    // ---- freenet/delta#52: when discovery starts, and what it may apply ----

    #[test]
    fn discovery_settling_is_gated_on_the_current_delegate_answering() {
        // Until it answers, an empty site list means "not found yet", and
        // saying "Welcome to Delta" is the data-loss impression #52 is about.
        // `arm_discovery_settle_if_ready` is not host-callable (it arms a wasm
        // timer), so pin its guard at the source level; the needle is assembled
        // at runtime so this test cannot satisfy itself via `include_str!`.
        let src = include_str!("delegate.rs");
        let body = src
            .split("fn arm_discovery_settle_if_ready()")
            .nth(1)
            .expect("arm_discovery_settle_if_ready must exist");
        let body = &body[..body.find("\n}\n").expect("body must be brace-bounded")];
        let needle = format!("{}{}", "!*CURRENT_KNOWN_SITES_", "ANSWERED.read()");
        assert!(
            body.contains(&needle),
            "the settle timer must not be armed before the current delegate has answered"
        );
    }

    /// Serialises the tests that mutate the process-global discovery
    /// generation, so they cannot interfere with each other under the default
    /// parallel test runner.
    static GENERATION_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The race, driven end to end: arm a timer, reconnect, then let the old
    /// timer fire.
    ///
    /// This is a real behavioural test, not a scrape — the generation counter
    /// is a plain atomic precisely so the sequence is drivable without a Dioxus
    /// runtime. Deleting the check in either timer makes the third assertion
    /// meaningless, and mutating `settle_timer_may_fire` to `true` fails it
    /// outright.
    #[test]
    fn a_timer_from_the_previous_round_cannot_settle_the_current_one() {
        let _guard = GENERATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        // t=0: the grace timer arms for the round in progress.
        let armed_before_drop = current_discovery_generation();
        assert!(
            settle_timer_may_fire(armed_before_drop),
            "a timer must be allowed to settle the round it was armed for"
        );

        // t=3s: socket drops, reconnect starts a new round.
        begin_new_discovery_generation();

        // t=6s: the ORIGINAL timer wakes. It must not settle the new round —
        // doing so puts the bare "Welcome to Delta" back up mid-recovery.
        assert!(
            !settle_timer_may_fire(armed_before_drop),
            "a timer armed before the reconnect must NOT settle the round that \
             replaced it; settling is idempotent, but idempotence says nothing \
             about which round a callback belongs to"
        );

        // A timer armed for the new round still works, or the spinner would
        // never come down.
        let armed_after_drop = current_discovery_generation();
        assert!(
            settle_timer_may_fire(armed_after_drop),
            "the reconnect's own timers must still be able to settle"
        );
    }

    /// A flapping socket must not resurrect an intermediate round either.
    #[test]
    fn only_the_newest_round_may_settle_after_repeated_flaps() {
        let _guard = GENERATION_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let first = current_discovery_generation();
        begin_new_discovery_generation();
        let second = current_discovery_generation();
        begin_new_discovery_generation();
        let third = current_discovery_generation();

        assert!(!settle_timer_may_fire(first));
        assert!(!settle_timer_may_fire(second));
        assert!(settle_timer_may_fire(third));
    }

    /// Both timers must consult the guard, and the reset must start the new
    /// round BEFORE arming the replacement fallback.
    ///
    /// The behavioural tests above prove the predicate is right; they cannot
    /// see whether the wasm-only timer bodies actually call it, nor the
    /// ordering inside `reset_legacy_migration_for_reconnect`. Needles are
    /// assembled at runtime.
    #[test]
    fn both_settle_timers_are_generation_guarded_and_the_reset_orders_correctly() {
        let src = include_str!("delegate.rs");
        let guard = format!("{}{}", "settle_timer_may_", "fire(generation)");

        for func in [
            "fn arm_discovery_settle_if_ready()",
            "pub fn arm_discovery_fallback()",
        ] {
            let body = src.split(func).nth(1).unwrap_or_else(|| {
                panic!("{func} must exist");
            });
            let body = &body[..body.find("\n}\n").expect("body must be brace-bounded")];
            assert!(
                body.contains(&guard),
                "{func} arms a timer that outlives its round, so it must check \
                 the generation before settling"
            );
        }

        let reset = src
            .split("pub fn reset_legacy_migration_for_reconnect()")
            .nth(1)
            .expect("reset must exist");
        let reset = &reset[..reset.find("\n}\n").expect("body must be brace-bounded")];

        let bump = format!("{}{}", "begin_new_discovery_", "generation()");
        let rearm = format!("{}{}", "arm_discovery_", "fallback()");
        let bump_at = reset
            .find(&bump)
            .expect("the reset must start a new discovery round");
        let rearm_at = reset
            .find(&rearm)
            .expect("the reset must arm a replacement fallback");
        assert!(
            bump_at < rearm_at,
            "the new round must start BEFORE the replacement fallback is armed, \
             or the fallback stamps itself with the round it is replacing and \
             retires itself immediately"
        );
    }

    /// `fire_legacy_migration` owns its own lifecycle latch against repeat
    /// dispatch.
    ///
    /// Its caller is the current delegate's `KnownSites` arm, and
    /// `register_delegate()` re-issues `load_known_sites()` on every reconnect,
    /// so the call site fires more than once by design. `fire_legacy_migration`
    /// must claim `LEGACY_SWEEP.try_begin(generation)` BEFORE iterating
    /// `legacy_sweep_plan()`, and must record send failures on every failure
    /// path (CBOR serialization, `web_api.send` error, and `WEB_API == None`)
    /// so a partial dispatch cannot seal as `Completed`. Needles are assembled
    /// at runtime so this test cannot satisfy itself via `include_str!`.
    #[test]
    fn the_legacy_sweep_latches_itself_against_repeat_dispatch() {
        let src = include_str!("delegate.rs");
        let body = src
            .split("fn fire_legacy_migration()")
            .nth(1)
            .expect("fire_legacy_migration must exist");
        let body = &body[..body.find("\n}\n").expect("body must be brace-bounded")];

        let latch = format!("{}{}", "if !LEGACY_SWEEP.try_", "begin(generation)");
        let loop_head = format!("{}{}", "in legacy_sweep_", "plan()");

        let latch_at = body
            .find(&latch)
            .expect("the sweep must claim its lifecycle slot before dispatching");
        let loop_at = body
            .find(&loop_head)
            .expect("the sweep must iterate legacy_sweep_plan() after taking its lifecycle slot");
        assert!(
            latch_at < loop_at,
            "the lifecycle latch must be claimed before dispatching probes"
        );
        let send_fail = format!("{}{}", "LEGACY_SWEEP.record_send_", "failure(generation)");
        assert_eq!(
            body.matches(&send_fail).count(),
            3,
            "all three failure branches (CBOR encode, web_api.send Err, WEB_API None) \
             must record a send failure so a partial dispatch cannot seal as Completed"
        );
        // If a >90 s startup outage settled discovery before the first sweep
        // started, reopening discovery must pair with arm_discovery_fallback().
        let reopen_at = body
            .find(&format!("{}{}", "reopen_site_", "discovery()"))
            .expect("fire_legacy_migration must reopen discovery if already settled");
        let fallback_at = body
            .find(&format!("{}{}", "arm_discovery_", "fallback()"))
            .expect("reopening discovery in fire_legacy_migration must re-arm fallback");
        assert!(
            reopen_at < fallback_at,
            "arm_discovery_fallback() must pair with reopen_site_discovery()"
        );
    }

    /// Pin the wasm-only completion and disconnect wiring that native unit
    /// tests cannot execute directly:
    /// - `arm_discovery_settle_if_ready` settles UI after `DISCOVERY_SETTLE_GRACE_MS`
    ///   (skipping if `has_send_failure`), then waits `LEGACY_SWEEP_COMPLETION_MS`,
    ///   checks current-delegate liveness, and only then seals `LEGACY_SWEEP`;
    /// - `arm_discovery_fallback` NEVER marks any sweep completed;
    /// - `start_delegate_secret_migration` claims `SECRET_MIGRATION` before
    ///   `spawn_local`, passes `WasmChannel::new(generation)`, gates sealing on
    ///   `report_may_seal_page_load`, `ConnectionStatus::Connected`, and a live
    ///   post-walk `GetPublicKey` ping;
    /// - `reset_legacy_migration_for_reconnect` routes both lifecycles and
    ///   bumps `SECRET_MIGRATION_GENERATION` + calls `abort_pending()` on
    ///   secret-migration disconnect.
    #[test]
    fn wasm_sweep_completion_and_disconnect_hooks_are_wired() {
        let src = include_str!("delegate.rs");
        let prod = &src[..src
            .find(&format!("{}{}", "#[cfg(test)]\nmod ", "tests"))
            .expect("test module marker")];
        let body_of = |sig: &str| -> &str {
            let rest = prod
                .split(sig)
                .nth(1)
                .unwrap_or_else(|| panic!("{sig} must exist"));
            &rest[..rest.find("\n}\n").expect("brace-bounded body")]
        };

        let grace = body_of("fn arm_discovery_settle_if_ready()");
        let ui_sleep = format!("{}{}", "DISCOVERY_SETTLE_", "GRACE_MS");
        let comp_sleep = format!("{}{}", "LEGACY_SWEEP_", "COMPLETION_MS");
        let has_pending = format!("{}{}", "has_pending_", "for(");
        let req_pk = format!("{}{}", "request_public_", "key()");
        let ping_sleep = format!("{}{}", "LIVENESS_PING_", "TIMEOUT_MS");
        let ping_check = format!("{}{}", "current_delegate_reply_", "seq() > seq_before");
        let conn_check = format!("{}{}", "ConnectionStatus::", "Connected");
        let mark_legacy = format!("{}{}", "LEGACY_SWEEP.mark_", "completed(generation)");
        let ui_at = grace.find(&ui_sleep).expect("must sleep UI grace window");
        let comp_at = grace
            .find(&comp_sleep)
            .expect("must wait LEGACY_SWEEP_COMPLETION_MS before sealing");
        let pending_at = grace
            .find(&has_pending)
            .expect("must check has_pending_for before sending GetPublicKey ping");
        let req_pk_at = grace
            .find(&req_pk)
            .expect("must send request_public_key() to prove liveness");
        let ping_sleep_at = grace
            .find(&ping_sleep)
            .expect("must wait LIVENESS_PING_TIMEOUT_MS for liveness reply");
        let ping_at = grace
            .find(&ping_check)
            .expect("must verify current-delegate liveness before sealing LEGACY_SWEEP");
        let mark_at = grace
            .find(&mark_legacy)
            .expect("must seal LEGACY_SWEEP after liveness proof");
        assert!(
            ui_at < comp_at
                && comp_at < pending_at
                && pending_at < req_pk_at
                && req_pk_at < ping_sleep_at
                && ping_sleep_at < ping_at
                && ping_at < mark_at,
            "UI grace settle, completion window, liveness ping, timeout, check, and mark_completed must stay in order"
        );
        assert!(
            grace[ping_at..mark_at].contains(&conn_check),
            "must re-check ConnectionStatus::Connected right before sealing LEGACY_SWEEP"
        );
        assert!(
            grace.contains(&format!(
                "{}{}",
                "!LEGACY_SWEEP.has_send_", "failure(generation)"
            )),
            "UI grace settle must not hide a known send failure"
        );
        assert!(
            grace
                .matches(&format!("{}{}", "settle_timer_may_", "fire(generation)"))
                .count()
                >= 3,
            "every sleep in arm_discovery_settle_if_ready must re-check settle_timer_may_fire"
        );
        assert!(
            grace
                .matches(&format!("{}{}", "SWEEP_SUSPEND_DRIFT_", "ALLOWANCE_MS"))
                .count()
                >= 3
                && grace.contains(&format!("{}{}", "js_sys::Date::", "now()")),
            "arm_discovery_settle_if_ready must guard grace, completion, and ping sleeps against OS/tab suspend drift"
        );

        // Pin that `handle_delegate_response` produces `CURRENT_DELEGATE_REPLY_SEQ`
        // strictly inside `if !is_legacy` and records observed legacy generations
        // in the `else` arm.
        let handle = body_of("pub fn handle_delegate_response(");
        let reply_branch_start = handle
            .find(&format!("{}{}", "if !is_", "legacy {"))
            .expect("handle_delegate_response must branch on !is_legacy");
        let reply_branch_end = reply_branch_start
            + handle[reply_branch_start..]
                .find("\n            }\n")
                .expect("if !is_legacy block must close");
        let reply_branch = &handle[reply_branch_start..reply_branch_end];
        let else_at = reply_branch
            .find("} else if")
            .expect("if !is_legacy must have an else branch for legacy generations");
        assert!(
            reply_branch[..else_at].contains(&format!("{}{}", "note_current_delegate_", "reply()")),
            "note_current_delegate_reply() must run strictly inside if !is_legacy"
        );
        assert!(
            reply_branch[else_at..]
                .contains(&format!("{}{}", "note_observed_legacy_", "generation(")),
            "note_observed_legacy_generation must run strictly in the legacy branch"
        );

        let fallback = body_of("pub fn arm_discovery_fallback()");
        let any_mark = format!("{}{}", ".mark_", "completed(");
        assert!(
            !fallback.contains(&any_mark),
            "the 90 s fallback timer must NEVER mark a sweep completed"
        );

        let secret = body_of("pub fn start_delegate_secret_migration()");
        let try_at = secret
            .find(&format!(
                "{}{}",
                "SECRET_MIGRATION.try_", "begin(generation)"
            ))
            .expect("start_delegate_secret_migration must claim SECRET_MIGRATION");
        let spawn_at = secret
            .find(&format!("{}{}", "spawn_", "local("))
            .expect("start_delegate_secret_migration must spawn async task");
        let chan_at = secret
            .find(&format!("{}{}", "WasmChannel::", "new(generation)"))
            .expect("start_delegate_secret_migration must pass generation to WasmChannel");
        let gate_at = secret
            .find(&format!(
                "{}{}",
                "report_may_seal_", "page_load(&report, observed_legacy_generations_mask())"
            ))
            .expect("start_delegate_secret_migration must check report_may_seal_page_load with observed mask");
        let ping_at = secret
            .find(&format!("{}{}", "DelegateRequest::", "GetPublicKey"))
            .expect("start_delegate_secret_migration must run a post-walk liveness ping");
        let seal_at = secret
            .find(&format!(
                "{}{}",
                "SECRET_MIGRATION.mark_", "completed(generation)"
            ))
            .expect("start_delegate_secret_migration must mark SECRET_MIGRATION completed");
        assert!(
            try_at < spawn_at
                && spawn_at < chan_at
                && chan_at < gate_at
                && gate_at < ping_at
                && ping_at < seal_at,
            "start_delegate_secret_migration must latch, run walk, check report, verify liveness, then seal"
        );
        let mark_saves_at = secret
            .find(&format!(
                "{}{}",
                "saves_before = *KNOWN_", "SITES_SAVES.peek()"
            ))
            .expect("start_delegate_secret_migration must note the saves made before the walk");
        let resave_at = secret
            .find(&format!(
                "{}{}",
                "resave_known_sites_", "if_saved_since(saves_before)"
            ))
            .expect(
                "start_delegate_secret_migration must redo saves its walk may have overwritten",
            );
        let interrupted_at = secret
            .find(&format!(
                "{}{}",
                "if !secret_migration_generation_is_", "current(generation)"
            ))
            .expect("start_delegate_secret_migration must stop when a disconnect interrupted it");
        assert!(
            mark_saves_at < spawn_at && chan_at < resave_at && resave_at < interrupted_at,
            "an interrupted walk must redo saves too, so the redo comes before the early return"
        );
        let post_ping = &secret[ping_at..seal_at];
        assert!(
            post_ping.contains(&format!(
                "{}{}",
                "secret_migration_generation_is_", "current(generation)"
            )) && post_ping.contains(&conn_check),
            "start_delegate_secret_migration must re-check generation and ConnectionStatus::Connected before sealing"
        );

        let reset = body_of("pub fn reset_legacy_migration_for_reconnect()");
        let secret_if = reset
            .find(&format!("{}{}", "if SECRET_MIGRATION.on_", "disconnect()"))
            .expect("reset must branch on SECRET_MIGRATION.on_disconnect()");
        let legacy_if = reset
            .find(&format!("{}{}", "if LEGACY_SWEEP.on_", "disconnect()"))
            .expect("reset must branch on LEGACY_SWEEP.on_disconnect()");
        assert!(
            secret_if < legacy_if,
            "SECRET_MIGRATION disconnect branch must precede LEGACY_SWEEP branch"
        );
        let secret_branch = &reset[secret_if..legacy_if];
        assert!(
            secret_branch.contains(&format!(
                "{}{}",
                "begin_new_secret_migration_", "generation()"
            )),
            "SECRET_MIGRATION branch must independently bump SECRET_MIGRATION_GENERATION"
        );
        assert!(
            secret_branch.contains(&format!("{}{}", "wasm_transport::abort_", "pending()")),
            "SECRET_MIGRATION branch must independently abort parked transport slots"
        );
    }

    #[test]
    fn applies_current_delegate_tombstone_when_not_live() {
        let tombstones = vec![tomb("abc")];
        let live: HashSet<&str> = HashSet::new();
        let result = filter_applicable_tombstones(&tombstones, false, false, &live);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].prefix, "abc");
    }

    #[test]
    fn skips_tombstone_for_live_site_even_from_current_delegate() {
        // User just re-visited "abc"; a stale tombstone for "abc" from the
        // current delegate must not clobber the live entry.
        let tombstones = vec![tomb("abc")];
        let live: HashSet<&str> = ["abc"].into_iter().collect();
        let result = filter_applicable_tombstones(&tombstones, false, false, &live);
        assert!(result.is_empty());
    }

    #[test]
    fn skips_legacy_tombstone_when_current_is_authoritative() {
        // Primary fix for "delete then re-visit vanishes": legacy delegate
        // still holds the old removal record, but the current delegate has
        // already responded without it.
        let tombstones = vec![tomb("abc")];
        let live: HashSet<&str> = HashSet::new();
        let result = filter_applicable_tombstones(&tombstones, true, true, &live);
        assert!(result.is_empty());
    }

    #[test]
    fn applies_legacy_tombstone_before_current_loaded() {
        // Pre-migration: current delegate hasn't responded yet, so legacy
        // tombstones still seed REMOVED_PREFIXES.
        let tombstones = vec![tomb("abc")];
        let live: HashSet<&str> = HashSet::new();
        let result = filter_applicable_tombstones(&tombstones, true, false, &live);
        assert_eq!(result.len(), 1);
    }

    #[test]
    fn skips_legacy_tombstone_when_site_is_live_even_before_current_loads() {
        // Even if current hasn't loaded, if the user explicitly re-added
        // a site (e.g. via hash-route visit before known_sites loaded),
        // a legacy tombstone must not yank it.
        let tombstones = vec![tomb("abc"), tomb("def")];
        let live: HashSet<&str> = ["abc"].into_iter().collect();
        let result = filter_applicable_tombstones(&tombstones, true, false, &live);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].prefix, "def");
    }

    #[test]
    fn empty_tombstones_yields_empty_result() {
        // Sanity: the function must handle an empty batch cleanly for
        // every flag combination, otherwise a future refactor could
        // regress the iterator path.
        let live_empty: HashSet<&str> = HashSet::new();
        let live_some: HashSet<&str> = ["abc"].into_iter().collect();
        for &is_legacy in &[false, true] {
            for &current_loaded in &[false, true] {
                for live in [&live_empty, &live_some] {
                    assert!(
                        filter_applicable_tombstones(&[], is_legacy, current_loaded, live)
                            .is_empty()
                    );
                }
            }
        }
    }

    #[test]
    fn applies_current_delegate_tombstone_after_current_loaded() {
        // Production steady-state case: the current delegate has
        // responded (CURRENT_SITES_LOADED=true), no live site for the
        // prefix, current delegate sends a tombstone. This must still
        // apply — the CURRENT_SITES_LOADED gate is only for LEGACY
        // tombstones, not current ones.
        let tombstones = vec![tomb("abc")];
        let live: HashSet<&str> = HashSet::new();
        let result = filter_applicable_tombstones(&tombstones, false, true, &live);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].prefix, "abc");
    }

    #[test]
    fn mixed_batch_partitions_correctly() {
        let tombstones = vec![tomb("live"), tomb("gone"), tomb("also-gone")];
        let live: HashSet<&str> = ["live"].into_iter().collect();
        let result = filter_applicable_tombstones(&tombstones, false, true, &live);
        let prefixes: Vec<&str> = result.iter().map(|t| t.prefix.as_str()).collect();
        assert_eq!(prefixes, vec!["gone", "also-gone"]);
    }

    // ---- freenet/delta#57: sweep completion vs interruption lifecycle ----

    #[test]
    fn completed_sweep_is_not_rerun_on_reconnect() {
        let lifecycle = SweepLifecycle::new();
        assert!(lifecycle.try_begin(0));
        assert!(lifecycle.mark_completed(0));
        assert_eq!(lifecycle.phase(), SweepPhase::Completed);
        // Repeated mark_completed on an already-completed sweep is a no-op.
        assert!(!lifecycle.mark_completed(0));

        // Socket drops after completion: must NOT reset or re-run.
        assert!(!lifecycle.on_disconnect());
        assert_eq!(lifecycle.phase(), SweepPhase::Completed);
        assert!(
            !lifecycle.try_begin(0),
            "a completed sweep must not re-run on reconnect"
        );
    }

    #[test]
    fn interrupted_sweep_is_rerun_on_reconnect() {
        let lifecycle = SweepLifecycle::new();
        assert!(lifecycle.try_begin(0));
        // Duplicate current KnownSites while in-flight must not re-dispatch.
        assert!(!lifecycle.try_begin(0));

        // Socket drops mid-sweep (#53 case): MUST reset so reconnect re-runs.
        assert!(lifecycle.on_disconnect());
        assert_eq!(lifecycle.phase(), SweepPhase::Idle);

        // Reconnect runs round 1 and finishes cleanly.
        assert!(lifecycle.try_begin(1));
        assert!(lifecycle.mark_completed(1));
        assert!(!lifecycle.on_disconnect());
        assert!(!lifecycle.try_begin(1));
    }

    #[test]
    fn stale_round_cannot_mark_current_sweep_completed() {
        let lifecycle = SweepLifecycle::new();
        assert!(lifecycle.try_begin(0));
        assert!(lifecycle.on_disconnect());
        assert!(lifecycle.try_begin(1));

        // Old timer from round 0 wakes during round 1: must NOT seal.
        assert!(!lifecycle.mark_completed(0));
        assert_eq!(
            lifecycle.phase(),
            SweepPhase::InFlight {
                round: 1,
                send_failed: false
            }
        );
        // Round 1 is still treated as in-flight if the socket drops again.
        assert!(lifecycle.on_disconnect());
    }

    #[test]
    fn send_failure_prevents_marking_sweep_completed() {
        let lifecycle = SweepLifecycle::new();
        assert!(lifecycle.try_begin(0));
        assert!(!lifecycle.has_send_failure(0));
        lifecycle.record_send_failure(0);
        assert!(lifecycle.has_send_failure(0));

        // Even if the completion check fires without a disconnect first, a
        // round with a send failure must not seal as Completed.
        assert!(!lifecycle.mark_completed(0));
        assert!(lifecycle.on_disconnect());
        assert!(lifecycle.try_begin(1));
    }

    #[test]
    fn stale_round_send_failure_does_not_poison_current_round() {
        let lifecycle = SweepLifecycle::new();
        assert!(lifecycle.try_begin(0));
        assert!(lifecycle.on_disconnect());
        assert!(lifecycle.try_begin(1));

        // Late spawn_local send failure from interrupted round 0 arrives while
        // round 1 is active: must NOT poison round 1.
        lifecycle.record_send_failure(0);
        assert!(!lifecycle.has_send_failure(1));
        assert!(lifecycle.mark_completed(1));
        assert_eq!(lifecycle.phase(), SweepPhase::Completed);
    }

    #[test]
    fn idle_sweep_cannot_be_marked_completed() {
        let lifecycle = SweepLifecycle::new();
        // E.g. 90 s fallback fires while node is offline before any sweep ran.
        assert!(!lifecycle.mark_completed(0));
        assert_eq!(lifecycle.phase(), SweepPhase::Idle);
        assert!(lifecycle.try_begin(0));
    }

    #[test]
    fn repeated_interruptions_never_permanently_strand_recovery() {
        let lifecycle = SweepLifecycle::new();
        for round in 0..10u64 {
            assert!(lifecycle.try_begin(round));
            assert!(lifecycle.on_disconnect());
            assert_eq!(lifecycle.phase(), SweepPhase::Idle);
        }
        // Once the network stabilizes on attempt 11, recovery still runs and
        // seals Completed.
        assert!(lifecycle.try_begin(10));
        assert!(lifecycle.mark_completed(10));
        assert!(!lifecycle.on_disconnect());
    }

    #[test]
    fn duplicate_disconnect_in_same_teardown_is_a_no_op() {
        let lifecycle = SweepLifecycle::new();
        assert!(lifecycle.try_begin(0));
        assert!(lifecycle.on_disconnect());
        assert!(!lifecycle.on_disconnect());
    }

    static SECRET_GEN_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn secret_migration_generation_invalidates_interrupted_walks() {
        let _guard = SECRET_GEN_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let first = current_secret_migration_generation();
        assert!(secret_migration_generation_is_current(first));

        begin_new_secret_migration_generation();
        let second = current_secret_migration_generation();
        assert_ne!(first, second);
        assert!(
            !secret_migration_generation_is_current(first),
            "an interrupted secret-migration walk must see its generation invalidated"
        );
        assert!(secret_migration_generation_is_current(second));
    }
}

/// The known-sites save, driven through the real `state` entry points and the
/// real response handler against a stand-in for the site delegate. The case
/// that matters is a tab left open while "Move to my peer" adds sites to the
/// stored list.
#[cfg(test)]
mod known_sites_save_tests {
    use super::*;
    use delta_core::{DelegateRequest, KnownSiteRecord};

    // Real prefixes must be 10 base58 characters or `visit_site` refuses them.
    const IN_TAB: &str = "AAAAAAAAAA";
    const MOVED: &str = "BBBBBBBBBB";
    const ADDED: &str = "CCCCCCCCCC";

    fn record(prefix: &str, name: &str) -> KnownSiteRecord {
        KnownSiteRecord {
            prefix: prefix.to_string(),
            name: name.to_string(),
            is_owner: true,
            contract_key_b58: Some(state::contract_key_from_prefix(prefix).encoded_contract_id()),
        }
    }

    /// The current delegate, as far as `delta:known_sites` goes: a store
    /// replaces the whole list, exactly like the shipped WASM.
    #[derive(Default)]
    struct FakeDelegate {
        stored: Vec<KnownSiteRecord>,
        stores: usize,
    }

    impl FakeDelegate {
        fn holding(stored: Vec<KnownSiteRecord>) -> Self {
            Self { stored, stores: 0 }
        }

        /// Answer everything the tab has sent, until it stops sending.
        fn answer_all(&mut self) {
            for _ in 0..20 {
                let sent = take_sent();
                if sent.is_empty() {
                    return;
                }
                for request in sent {
                    match request {
                        DelegateRequest::GetKnownSites => {
                            reply(DelegateResponse::KnownSites(self.stored.clone()))
                        }
                        DelegateRequest::StoreKnownSites { sites } => {
                            self.stored = sites;
                            self.stores += 1;
                            reply(DelegateResponse::SitesStored);
                        }
                        _ => {}
                    }
                }
            }
            panic!("the tab and the delegate never stopped talking");
        }

        fn live(&self) -> Vec<(&str, &str)> {
            let mut live: Vec<_> = self
                .stored
                .iter()
                .filter(|r| !r.is_tombstone())
                .map(|r| (r.prefix.as_str(), r.name.as_str()))
                .collect();
            live.sort();
            live
        }

        fn removed(&self) -> Vec<&str> {
            self.stored
                .iter()
                .filter(|r| r.is_tombstone())
                .map(|r| r.prefix.as_str())
                .collect()
        }
    }

    /// Requests sent to the CURRENT delegate since the last call.
    fn take_sent() -> Vec<DelegateRequest> {
        let current = current_delegate_key();
        SENT_REQUESTS
            .with(|sent| std::mem::take(&mut *sent.borrow_mut()))
            .into_iter()
            .filter(|(key, _)| *key == current)
            .map(|(_, request)| request)
            .collect()
    }

    fn reply_from(key: DelegateKey, response: DelegateResponse) {
        let mut payload = Vec::new();
        into_writer(&response, &mut payload).unwrap();
        handle_delegate_response(
            key,
            vec![OutboundDelegateMsg::ApplicationMessage(
                ApplicationMessage::new(payload),
            )],
        );
    }

    fn reply(response: DelegateResponse) {
        reply_from(current_delegate_key(), response);
    }

    /// Run `test` as one browser tab: fresh signals, no component tree.
    fn in_tab(test: impl FnOnce()) {
        let mut dom = VirtualDom::new(|| rsx! {});
        dom.rebuild_in_place();
        dom.in_runtime(test);
    }

    /// A tab that loaded while the delegate held only `IN_TAB`, after which
    /// the import added `MOVED` to the stored list behind its back.
    fn stale_tab() -> FakeDelegate {
        let mut delegate = FakeDelegate::holding(vec![record(IN_TAB, "In tab")]);
        load_known_sites();
        delegate.answer_all();
        assert!(state::SITES.read().contains_key(IN_TAB), "fixture: loaded");
        assert_eq!(delegate.stores, 0, "loading alone must not write");
        delegate.stored.push(record(MOVED, "Moved"));
        delegate
    }

    /// The node answers a registration with no messages. Only then may the tab
    /// ask for the list, or the request can overtake the registration and fail.
    #[test]
    fn the_list_is_loaded_when_the_registration_is_answered() {
        in_tab(|| {
            let mut delegate = FakeDelegate::holding(vec![record(IN_TAB, "In tab")]);
            handle_delegate_response(legacy_delegate_key(0), Vec::new());
            assert!(take_sent().is_empty());
            handle_delegate_response(current_delegate_key(), Vec::new());
            delegate.answer_all();
            assert!(state::SITES.read().contains_key(IN_TAB));
        });
        let src = include_str!("delegate.rs");
        let register = src.split("pub fn register_delegate()").nth(1).unwrap();
        let register = &register[..register.find("\n}\n").unwrap()];
        assert!(!register.contains("load_known_sites") && !register.contains("request_public_key"));
    }

    /// What a cleared delegate answers (see `old_copies`) is nobody's key.
    #[test]
    fn a_cleared_delegate_adds_no_key_and_no_owner() {
        in_tab(|| {
            let blank = super::super::old_copies::BLANK_KEY;
            let owner = ed25519_dalek::SigningKey::from_bytes(&blank).verifying_key();
            reply_from(
                legacy_delegate_key(0),
                DelegateResponse::SigningKey(blank.to_vec()),
            );
            reply_from(legacy_delegate_key(0), DelegateResponse::PublicKey(owner));
            assert!(take_sent().is_empty());
            assert!(OWNER_PREFIXES.read().is_empty());
        });
    }

    const V10: usize = 9;
    const V11: usize = 10;
    const V12: usize = 11;

    fn earlier_list(generation: usize, records: Vec<KnownSiteRecord>) {
        let records = DelegateResponse::KnownSites(records);
        reply_from(legacy_delegate_key(generation), records);
    }

    #[test]
    fn sites_from_v11_are_added_to_the_list_but_not_older_ones() {
        in_tab(|| {
            let mut delegate = FakeDelegate::holding(vec![record(IN_TAB, "In tab")]);
            load_known_sites();
            delegate.answer_all();
            earlier_list(V11, vec![record(MOVED, "Moved")]);
            earlier_list(V10, vec![record(ADDED, "Older")]);
            delegate.answer_all();
            assert_eq!(delegate.live(), [(IN_TAB, "In tab"), (MOVED, "Moved")]);
        });
    }

    #[test]
    fn a_site_removed_under_v12_does_not_come_back_from_v11() {
        in_tab(|| {
            let mut delegate = FakeDelegate::holding(vec![]);
            load_known_sites();
            delegate.answer_all();
            earlier_list(V12, vec![KnownSiteRecord::tombstone(MOVED)]);
            earlier_list(V11, vec![record(MOVED, "Moved"), record(IN_TAB, "In tab")]);
            delegate.answer_all();
            assert_eq!(delegate.live(), [(IN_TAB, "In tab")]);
            assert_eq!(delegate.removed(), [MOVED]);
        });
    }

    /// Its key slot is cleared after that, and then nothing else says so.
    #[test]
    fn an_owner_that_only_an_earlier_delegate_knows_is_saved() {
        in_tab(|| {
            let owner = ed25519_dalek::SigningKey::from_bytes(&[1; 32]).verifying_key();
            let mut visited = record(&delta_core::pubkey_to_prefix(&owner), "Mine");
            visited.is_owner = false;
            let mut delegate = FakeDelegate::holding(vec![visited]);
            load_known_sites();
            delegate.answer_all();
            assert!(!delegate.stored[0].is_owner, "fixture: not known yet");
            reply_from(legacy_delegate_key(0), DelegateResponse::PublicKey(owner));
            delegate.answer_all();
            assert!(delegate.stored[0].is_owner);
        });
    }

    /// These calls are not compiled for the tests, so their source is checked.
    #[test]
    fn earlier_replies_are_reduced_first_and_earlier_delegates_cleared() {
        let src = include_str!("delegate.rs");
        let body_of = |sig: &str| {
            let rest = src.split(sig).nth(1).unwrap();
            &rest[..rest.find("\n}\n").unwrap()]
        };
        let handler = body_of("pub fn handle_delegate_response(");
        let at = |what: &str| handler.find(what).unwrap();
        assert!(at("old_replies::signed_part(") < at("wasm_transport::offer_response("));
        let migration = body_of("pub fn start_delegate_secret_migration()");
        let (walk, after) = migration.split_once(".await;").unwrap();
        assert!(walk.contains("migration::TellDone") && walk.contains("clear_old_copies("));
        assert!(after.contains("clear_old_copies(generation, on_this_node(), None).await"));
    }

    #[test]
    fn adding_a_site_in_a_stale_tab_keeps_the_moved_site() {
        in_tab(|| {
            let mut delegate = stale_tab();
            state::visit_site(ADDED.to_string());
            delegate.answer_all();
            assert_eq!(
                delegate.live(),
                [(IN_TAB, "In tab"), (MOVED, "Moved"), (ADDED, "Loading...")]
            );
            // The tab learns about it too, still as the owner.
            let sites = state::SITES.read();
            assert!(sites[MOVED].role == state::SiteRole::Owner);
        });
    }

    #[test]
    fn renaming_a_site_in_a_stale_tab_keeps_the_moved_site_and_the_new_name() {
        in_tab(|| {
            let mut delegate = stale_tab();
            state::rename_site(IN_TAB, "Renamed".to_string());
            delegate.answer_all();
            assert_eq!(delegate.live(), [(IN_TAB, "Renamed"), (MOVED, "Moved")]);
        });
    }

    #[test]
    fn removing_a_site_in_a_stale_tab_removes_only_that_site() {
        in_tab(|| {
            let mut delegate = stale_tab();
            state::remove_site(IN_TAB);
            delegate.answer_all();
            assert_eq!(delegate.live(), [(MOVED, "Moved")]);
            assert_eq!(delegate.removed(), [IN_TAB]);
            assert!(!state::SITES.read().contains_key(IN_TAB));

            // And it stays removed through a later save from the same tab.
            state::visit_site(ADDED.to_string());
            delegate.answer_all();
            assert_eq!(delegate.live(), [(MOVED, "Moved"), (ADDED, "Loading...")]);
            assert_eq!(delegate.removed(), [IN_TAB]);
        });
    }

    #[test]
    fn a_removal_the_tab_never_saw_is_kept() {
        in_tab(|| {
            let mut delegate = stale_tab();
            delegate
                .stored
                .push(KnownSiteRecord::tombstone("DDDDDDDDDD"));
            state::visit_site(ADDED.to_string());
            delegate.answer_all();
            assert_eq!(delegate.removed(), ["DDDDDDDDDD"]);
        });
    }

    #[test]
    fn adding_a_removed_site_back_beats_its_stored_removal() {
        in_tab(|| {
            let mut delegate = stale_tab();
            state::remove_site(IN_TAB);
            delegate.answer_all();
            state::visit_site(IN_TAB.to_string());
            delegate.answer_all();
            assert_eq!(delegate.live(), [(IN_TAB, "Loading..."), (MOVED, "Moved")]);
            assert!(delegate.removed().is_empty());
        });
    }

    #[test]
    fn a_site_added_before_the_first_load_does_not_replace_the_stored_list() {
        in_tab(|| {
            let mut delegate = FakeDelegate::holding(vec![record(IN_TAB, "In tab")]);
            state::visit_site(ADDED.to_string());
            delegate.answer_all();
            assert_eq!(delegate.live(), [(IN_TAB, "In tab"), (ADDED, "Loading...")]);
        });
    }

    #[test]
    fn a_legacy_contribution_does_not_replace_the_stored_list() {
        in_tab(|| {
            let mut delegate = stale_tab();
            let newest = legacy_delegate_key(LEGACY_DELEGATES.len() - 1);
            reply_from(
                newest,
                DelegateResponse::KnownSites(vec![record(ADDED, "Legacy")]),
            );
            delegate.answer_all();
            assert_eq!(
                delegate.live(),
                [(IN_TAB, "In tab"), (MOVED, "Moved"), (ADDED, "Legacy")]
            );
        });
    }

    /// The node never answers the read (the socket dropped). Writing blind
    /// would drop the moved site, so the save waits for the reconnect, which
    /// reads the list again.
    #[test]
    fn a_save_whose_read_is_lost_is_written_after_the_next_load() {
        in_tab(|| {
            let mut delegate = stale_tab();
            state::visit_site(ADDED.to_string());
            let lost = take_sent();
            assert!(
                !lost
                    .iter()
                    .any(|r| matches!(r, DelegateRequest::StoreKnownSites { .. })),
                "must not write before reading the stored list"
            );

            load_known_sites();
            delegate.answer_all();
            assert_eq!(
                delegate.live(),
                [(IN_TAB, "In tab"), (MOVED, "Moved"), (ADDED, "Loading...")]
            );
        });
    }

    #[test]
    fn an_unreadable_stored_list_does_not_block_saving() {
        in_tab(|| {
            state::visit_site(ADDED.to_string());
            take_sent();
            // An unrelated error must not release the save.
            reply(DelegateResponse::Error("stored key is not 32 bytes".into()));
            assert!(take_sent().is_empty());
            // Nor must an old delegate's unreadable list.
            reply_from(
                legacy_delegate_key(LEGACY_DELEGATES.len() - 1),
                DelegateResponse::Error("deserialize known sites: bad CBOR".into()),
            );
            assert!(take_sent().is_empty());

            reply(DelegateResponse::Error(
                "deserialize known sites: bad CBOR".into(),
            ));
            let mut delegate = FakeDelegate::default();
            for request in take_sent() {
                if let DelegateRequest::StoreKnownSites { sites } = request {
                    delegate.stored = sites;
                }
            }
            assert_eq!(delegate.live(), [(ADDED, "Loading...")]);
        });
    }

    /// A predecessor's answer says nothing about what the current delegate
    /// holds, so it must not release the save.
    #[test]
    fn a_legacy_answer_does_not_release_a_pending_save() {
        in_tab(|| {
            state::visit_site(ADDED.to_string());
            take_sent();
            reply_from(
                legacy_delegate_key(LEGACY_DELEGATES.len() - 1),
                DelegateResponse::KnownSites(vec![record(IN_TAB, "Legacy")]),
            );
            assert!(!take_sent()
                .iter()
                .any(|r| matches!(r, DelegateRequest::StoreKnownSites { .. })));
        });
    }

    #[test]
    fn a_save_the_migration_overwrote_is_written_again() {
        in_tab(|| {
            let mut delegate = stale_tab();
            let mark = *KNOWN_SITES_SAVES.peek();
            resave_known_sites_if_saved_since(mark);
            assert!(take_sent().is_empty(), "nothing saved, nothing to redo");

            state::visit_site(ADDED.to_string());
            delegate.answer_all();
            // The migration read the list before that save and stores it after.
            delegate.stored = vec![record(IN_TAB, "In tab"), record(MOVED, "Moved")];
            resave_known_sites_if_saved_since(mark);
            delegate.answer_all();
            assert_eq!(
                delegate.live(),
                [(IN_TAB, "In tab"), (MOVED, "Moved"), (ADDED, "Loading...")]
            );
        });
    }

    /// The import can store an owner record for a site this tab only visits.
    #[test]
    fn saving_keeps_ownership_the_import_added_to_a_visited_site() {
        in_tab(|| {
            let mut visited = record(IN_TAB, "In tab");
            visited.is_owner = false;
            let mut delegate = FakeDelegate::holding(vec![visited]);
            load_known_sites();
            delegate.answer_all();
            assert!(state::SITES.read()[IN_TAB].role == state::SiteRole::Visitor);

            delegate.stored = vec![record(IN_TAB, "In tab")];
            state::visit_site(ADDED.to_string());
            delegate.answer_all();
            let stored = delegate.stored.iter().find(|r| r.prefix == IN_TAB);
            assert!(stored.unwrap().is_owner);
        });
    }

    #[test]
    fn a_finished_save_is_not_repeated_by_later_loads() {
        in_tab(|| {
            let mut delegate = stale_tab();
            state::visit_site(ADDED.to_string());
            delegate.answer_all();
            assert_eq!(delegate.stores, 1);
            load_known_sites();
            delegate.answer_all();
            assert_eq!(delegate.stores, 1);
        });
    }

    /// `store_known_sites` replaces the stored list with whatever this tab
    /// holds, so only the function that runs after the merge may call it.
    #[test]
    fn only_the_merged_save_replaces_the_stored_list() {
        let src = include_str!("delegate.rs");
        let production = &src[..src
            .find(&format!("{}{}", "#[cfg(test)]\nmod ", "tests"))
            .expect("test module marker")];
        let calls = production
            .lines()
            .filter(|l| l.trim() == format!("{}{}", "store_known_", "sites();"))
            .count();
        assert_eq!(calls, 1);
        assert_eq!(
            production
                .matches(&format!(
                    "{}{}",
                    "DelegateRequest::StoreKnown", "Sites { sites:"
                ))
                .count(),
            1
        );
    }
}
