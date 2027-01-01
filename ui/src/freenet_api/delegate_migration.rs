//! Delegate secret migration on `freenet-migrate` 0.5.0.
//!
//! A delegate's address is `BLAKE3(BLAKE3(wasm) ‖ params)`, so any rebuild
//! re-keys it and the successor starts with an EMPTY secret store. Delta's
//! delegate holds each site's Ed25519 **signing key**; losing it means
//! permanently losing write authority over that site. Delta has hand-rolled the
//! recovery sweep in [`super::delegate`] since V2; this module moves the
//! decision-making onto the shared, reviewed, property-tested library so the
//! walk order, marker bookkeeping, withholding and per-predecessor
//! classification live in one place instead of being re-derived per app.
//!
//! # This is a UI-side adoption — the delegate WASM does NOT change
//!
//! The delegate WASM is byte-identical before and after this module was added,
//! and that is load-bearing: changing it would re-key the delegate and create
//! exactly the data-loss event the module exists to prevent. It is possible
//! because Delta's existing delegate protocol already has both halves of the
//! writer seam — `StoreSigningKey { key_bytes, prefix }` and
//! `StoreKnownSites { sites }` — so the successor's own import path is
//! reachable entirely from the client.
//!
//! Concretely, nothing here lives in `delegates/site-delegate`, and the module
//! is not reachable from it. `delegate_migration_is_ui_side_only` pins that the
//! secret-key names this module writes are exactly the ones the delegate
//! already understands, so a future edit cannot quietly require a new delegate
//! request variant (which would re-key the WASM).
//!
//! # Why the app supplies the writer (0.5.0's breaking change)
//!
//! 0.5.0 replaced the raw `(key, value)` pair copier with
//! [`SuccessorSecretsIo`], because a pair copy is wrong for any app whose
//! stored entries have cross-entry invariants. **Delta is exactly such an app:**
//! `delta:known_sites` is a single entry holding the WHOLE site list, and
//! `StoreKnownSites` REPLACES it. A pair copier would either skip it
//! never-clobber (stranding every site that only exists on the predecessor) or
//! write it verbatim (destroying every site the user added on the successor).
//! Neither is acceptable, and no `SecretSelectionPolicy` setting fixes it —
//! which is the whole reason the writer seam exists. [`merge_known_sites`] does
//! the read-merge-write instead.
//!
//! # The four hard constraints this adapter is built around
//!
//! 1. **Never-clobber.** The library's driver does NOT enforce newest-wins;
//!    under [`SecretSelectionPolicy::UnionAllGenerations`] that guarantee rests
//!    ENTIRELY on this writer declining a key the successor already holds. An
//!    overwrite-semantics writer ends up installing the OLDEST generation's
//!    value and reporting cleanly. Every arm of [`DeltaSuccessorIo::write_secret`]
//!    therefore reads the successor first and returns
//!    [`ItemWrite::AlreadyAuthoritative`] when it already has a value.
//! 2. **`StoreKnownSites` replaces the whole list**, so it gets a read-merge-write
//!    (see [`merge_known_sites`]).
//! 3. **Markers must be durable when `record_marker` returns**, not batched with
//!    items — a writer that routes markers through the same flush loses the
//!    sticky-data flag on failure. [`MigrationMarkerStore`] is a separate,
//!    synchronous-on-return path for that reason. See the honest bound on
//!    marker durability in this module's `MigrationMarkerStore` docs.
//! 4. **[`SecretSelectionPolicy::UnionAllGenerations`]**, because the default
//!    halts the walk at the first silent predecessor and silence is the ORDINARY
//!    case for Delta's old delegates (any generation the reached node never
//!    registered is silent, and an export sub-request that times out fails
//!    the whole fetch rather than sealing a partial one — freenet/delta#100).
//!
//! # Honest bounds (do not design as though these are covered)
//!
//! * **Withholding is run-scoped** (freenet-migrate#15). A transiently
//!   unreachable NEWEST predecessor on a later run can still let an older
//!   generation permanently seal its value over the newest one, with a report
//!   that reads clean. Nothing in this module fixes that; it is acknowledged by
//!   the [`UnionAck`] we construct.
//! * **`imported_total()` under-reports** (freenet-migrate#16), so it is never
//!   rendered to the user here.
//! * **Union resurrects delete-by-absence data.** For Delta this is bounded, not
//!   absent: removals since delegate V3 are TOMBSTONE records rather than
//!   absences, and [`merge_known_sites`] honours them, so a union cannot
//!   resurrect a site removed in the tombstone era. A site removed under V1/V2
//!   (pre-tombstone) can still come back. That is the same pre-existing residual
//!   the contract half carries for its oldest generation.

use freenet_migrate::{
    DelegateLineageEntry, DelegateMigrationReport, ItemWrite, MarkerQuery, MigrationAuthorization,
    MigrationMarker, PredecessorSecretsIo, RecoveredSecret, SecretPair, SecretSelectionPolicy,
    SuccessorSecretsIo, UnionAck,
};
use freenet_stdlib::prelude::DelegateKey;
use std::collections::BTreeMap;
use std::future::Future;

use delta_core::{DelegateRequest, DelegateResponse, KnownSiteRecord};

/// The delegate's legacy single-slot signing key.
///
/// Must match `LEGACY_SIGNING_KEY` in `delegates/site-delegate/src/lib.rs`.
pub const SECRET_SIGNING_KEY_LEGACY: &str = "delta:signing_key";
/// Prefix of the delegate's per-site signing-key slots.
///
/// Must match `signing_key_for` in `delegates/site-delegate/src/lib.rs`.
pub const SECRET_SIGNING_KEY_PREFIX: &str = "delta:signing_key:";
/// The delegate's known-sites list. A SINGLE entry holding the whole list.
///
/// Must match `KNOWN_SITES_STORAGE_KEY` in `delegates/site-delegate/src/lib.rs`.
pub const SECRET_KNOWN_SITES: &str = "delta:known_sites";
/// Prefix of the delegate's per-site state backups.
pub const SECRET_SITE_STATE_PREFIX: &str = "delta:site_state:";

// ---------------------------------------------------------------------------
// Transport seam
// ---------------------------------------------------------------------------

/// One request/response round-trip against a specific delegate.
///
/// Delta's production transport is fire-and-forget (`send_to_delegate_key`
/// pushes a `ClientRequest` and the reply lands later in the global
/// [`super::delegate::handle_delegate_response`]), so the wasm implementation
/// correlates replies via the [`correlation`] registry: by delegate key, reply
/// kind, and whatever identity the reply itself carries — the protocol has no
/// request ids, and the concurrently-running legacy sweep sends the same
/// request kinds to the same delegates, so a same-kind reply is NOT proof it
/// answers this request. Callers must therefore treat a reply as evidence only
/// of what its content proves (see [`DeltaSuccessorIo::has_signing_key`] and
/// [`DeltaPredecessorIo::fetch_secrets`] for the two places that matters).
/// Abstracting the round-trip here is what lets the whole adapter — and the
/// differential against the shipped sweep — run natively in unit tests rather
/// than only in a browser.
///
/// # Contract
///
/// * `Ok(Some(response))` — the delegate EXECUTED and replied.
///   [`DelegateResponse::Error`] is such a reply: an old delegate answering
///   "no signing key stored" has demonstrably executed, which is precisely the
///   distinction [`PredecessorSecretsIo::probe_executable`] needs.
/// * `Ok(None)` — no reply within the implementation's bound. The delegate could
///   not execute, is not registered on this node, or the request was lost.
/// * `Err(_)` — the transport itself is broken; aborts the migration.
pub trait DeltaDelegateChannel {
    /// Transport error type.
    type Error: core::fmt::Debug;

    /// Send `request` to `target` and await its reply.
    ///
    /// Takes `&self` deliberately. [`migrate_delegate_secrets`] holds the
    /// predecessor reader and the successor writer as two simultaneous `&mut`
    /// borrows, and BOTH need the transport, so a `&mut self` method here cannot
    /// be shared between them. Implementations use interior mutability (the wasm
    /// one is a thread-local pending-reply registry, which needs no `&mut`
    /// anyway). Implementations MUST NOT hold an internal borrow across the
    /// returned future's awaits.
    ///
    /// [`migrate_delegate_secrets`]: freenet_migrate::migrate_delegate_secrets
    fn request(
        &self,
        target: &DelegateKey,
        request: DelegateRequest,
    ) -> impl Future<Output = Result<Option<DelegateResponse>, Self::Error>>;
}

/// Durable storage for the library's per-predecessor migration markers.
///
/// # Durability is the whole point of this being separate
///
/// [`SuccessorSecretsIo::record_marker`] requires the marker to be durable WHEN
/// IT RETURNS, not merely queued. Routing markers through the same path as items
/// loses the `InProgress` marker exactly when a batch fails, which drops the
/// sticky-data flag: a retry then computes `saw_data` from that run alone, and a
/// predecessor that answers empty on the retry seals `Done { had_data: false }`,
/// misclassifying a data-bearing generation as `NoData`.
///
/// # Honest bound on where Delta can put them
///
/// Delta's delegate has NO generic secret-set request — it exposes only
/// `StoreSigningKey` / `StoreKnownSites` / `StoreSiteState`. Adding one would
/// re-key the delegate WASM, which is the exact event being migrated away from.
/// So markers cannot live in the delegate, and they go to `localStorage`
/// instead. In the production gateway iframe `localStorage` is unavailable (an
/// opaque origin makes `window.localStorage` throw), so there the markers are
/// PAGE-LIFETIME only.
///
/// The consequence is bounded, and it is a re-run cost rather than a correctness
/// one: with no durable `Done` marker the migration re-walks its predecessors on
/// the next page load. That is safe because every write is never-clobber and
/// idempotent, so a re-walk writes nothing new. What a durable marker would
/// additionally buy is anti-resurrection ("a completed `Done` is never
/// re-imported, so a stray re-run cannot resurrect secrets the user deleted
/// afterwards") — and for Delta that job is already done by the TOMBSTONE
/// convention, which is durable in the delegate itself. See
/// `AGENTS.md` "Known-Sites Tombstone Convention".
pub trait MigrationMarkerStore {
    /// Marker-store error type.
    type Error: core::fmt::Debug;

    /// Read the recorded marker for `predecessor`.
    fn load(&self, predecessor: &DelegateKey) -> Result<Option<MigrationMarker>, Self::Error>;

    /// Persist `marker` for `predecessor`. Must be durable when this returns.
    fn store(
        &mut self,
        predecessor: &DelegateKey,
        marker: MigrationMarker,
    ) -> Result<(), Self::Error>;
}

// ---------------------------------------------------------------------------
// Predecessor side: reconstructing pairs from Delta's own protocol
// ---------------------------------------------------------------------------

/// Reads predecessors through Delta's own delegate protocol.
///
/// Delta's delegate has no "enumerate all secrets" request, and adding one would
/// re-key it. So [`fetch_secrets`](PredecessorSecretsIo::fetch_secrets)
/// RECONSTRUCTS the pair list from the requests the delegate already
/// understands, which is what the trait means by "via the app's own delegate
/// protocol":
///
/// * `GetKnownSites` yields the site list, and with it the set of prefixes.
/// * `GetSigningKeyForPrefix { prefix }` yields each per-site key (V8+).
/// * `GetSigningKey` yields the legacy single-slot key (V4+).
/// * `GetSiteState { prefix }` yields each state backup.
///
/// `extra_prefixes` seeds prefixes the caller already knows about locally, so a
/// site whose key is stranded in a predecessor is still probed even when that
/// predecessor's own `GetKnownSites` comes back empty or unsupported.
///
/// # Silence is never absence
///
/// [`fetch_secrets`](PredecessorSecretsIo::fetch_secrets) runs only after
/// [`probe_executable`](PredecessorSecretsIo::probe_executable) got a reply, so
/// a later sub-request that goes unanswered is a lost or timed-out request, not
/// "nothing stored". Returning `Ok` without its contribution would hand the
/// library a SMALLER export it cannot tell from a complete one, and the library
/// would seal the predecessor `Done` with the missing secrets never asked for
/// again (freenet/delta#100). So silence, and any reply that does not answer the
/// request, fails the whole fetch: the predecessor is reported `Unresponsive`,
/// earns no marker, and is re-walked on the next load.
///
/// The one silence that IS expected is a request the predecessor's WASM cannot
/// deserialize at all: the node reports that as a client-API error carrying no
/// delegate key, which the UI drops, so it arrives here as `Ok(None)`. Such a
/// request is therefore never SENT — [`PredecessorCapabilities`] says which
/// requests each generation understands — rather than sent and its silence
/// excused, which would make a timeout and "unsupported" indistinguishable.
///
/// Two bounds, stated so nobody designs as though they were covered:
///
/// * **All or nothing per predecessor.** A sub-request that fails on EVERY
///   load (say, a reply too large to ever arrive) withholds that whole
///   predecessor's export, not just the one item. That is the price of never
///   sealing a partial export, and it surfaces as `Unresponsive`, not as a
///   silent loss.
/// * **A mis-correlated absence answer is still accepted as absence.** The
///   signing-key absence error names no prefix, so a concurrent sweep probe's
///   "no key" reply that resolves our `GetSigningKeyForPrefix { p }` await is
///   indistinguishable from p's own answer, and the export can then be
///   sealed without p's key. Our real reply then falls through to the
///   shipped sweep's `SigningKey` arm, which stores it on the successor
///   content-addressed, so the key still lands; this adapter alone does not
///   guarantee it.
pub struct DeltaPredecessorIo<'a, C: DeltaDelegateChannel> {
    channel: &'a C,
    extra_prefixes: Vec<String>,
    /// Per-predecessor capabilities, by delegate key. A predecessor missing
    /// from the map is assumed to understand every request, which is the
    /// conservative direction: a wrongly-assumed capability makes that
    /// predecessor visibly `Unresponsive` on every load, a wrongly-denied one
    /// silently drops data. (The library only ever fetches lineage entries, so
    /// the fallback is not reached in practice;
    /// `capabilities_are_keyed_by_the_real_delegate_key` pins that.)
    capabilities: BTreeMap<Vec<u8>, PredecessorCapabilities>,
}

impl<'a, C: DeltaDelegateChannel> DeltaPredecessorIo<'a, C> {
    /// Wrap `channel`, additionally probing `extra_prefixes` on every predecessor.
    ///
    /// `lineage` supplies each predecessor's generation, from which
    /// [`PredecessorCapabilities::of_generation`] decides which requests it is
    /// sent.
    pub fn new(
        channel: &'a C,
        extra_prefixes: Vec<String>,
        lineage: &[DelegateLineageEntry],
    ) -> Self {
        Self {
            channel,
            extra_prefixes,
            capabilities: lineage
                .iter()
                .map(|entry| {
                    (
                        entry.delegate_key.to_vec(),
                        PredecessorCapabilities::of_generation(entry.generation),
                    )
                })
                .collect(),
        }
    }

    fn capabilities_of(&self, predecessor: &DelegateKey) -> PredecessorCapabilities {
        self.capabilities
            .get(predecessor.bytes())
            .copied()
            .unwrap_or(PredecessorCapabilities::ALL)
    }
}

/// Which of the export requests a predecessor delegate generation understands.
///
/// `GetPublicKey` is understood by every generation (V1+), which is why it is
/// the executability probe, and is not listed. The others were added over
/// time; an older WASM fails to deserialize them, which reaches the UI as
/// silence (see [`DeltaPredecessorIo`]).
///
/// The thresholds are 0-based generation indices into `legacy_delegates.toml`
/// (index 0 is "V1"). They were established from the WASM blobs themselves,
/// NOT from the entries' descriptions (whose naming convention changed at V4:
/// V1–V3 name the blob a commit introduced, V4 onward the blob a commit
/// replaced). The delegate WASM is checked in at
/// `ui/public/contracts/site_delegate.wasm`; for every registry entry the git
/// blob whose BLAKE3 equals its `code_hash` was found and searched for each
/// request variant's name, which serde embeds in the binary:
///
/// | entry | index | `GetKnownSites` | `GetSigningKey` | `GetSiteState` | `GetSigningKeyForPrefix` |
/// |-------|-------|-----------------|-----------------|----------------|--------------------------|
/// | V1–V2 | 0–1   | no              | no              | no             | no                       |
/// | V3    | 2     | yes             | no              | no             | no                       |
/// | V4    | 3     | yes             | yes             | no             | no                       |
/// | V5–V7 | 4–6   | yes             | yes             | yes            | no                       |
/// | V8+   | 7+    | yes             | yes             | yes            | yes                      |
///
/// So a V1–V3 predecessor's signing key cannot be read through the delegate
/// protocol at all: those generations had no export request. Neither this
/// adapter nor the hand-rolled sweep can recover it; only a node-side
/// copy-forward that reads storage directly could. Such a predecessor is
/// sealed with what it CAN export (V3's site list, or nothing), and the report
/// reads complete for it even when its `GetPublicKey` proved a key is stored.
/// Failing its fetch instead would only re-walk it forever with the same
/// result, and would withhold V3's site list as well.
///
/// `generation_capabilities_match_the_registry` pins the index-to-blob
/// identity this table rests on (the blob inspection itself was a one-off
/// manual check; the blobs live only in git history).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PredecessorCapabilities {
    /// Understands `GetKnownSites`.
    pub known_sites: bool,
    /// Understands `GetSigningKey` (the legacy single slot).
    pub signing_key: bool,
    /// Understands `GetSiteState`.
    pub site_state: bool,
    /// Understands `GetSigningKeyForPrefix`.
    pub per_prefix_key: bool,
}

impl PredecessorCapabilities {
    /// First generation index (V3) that understands `GetKnownSites`.
    pub const FIRST_WITH_KNOWN_SITES: u32 = 2;
    /// First generation index (V4) that understands `GetSigningKey`.
    pub const FIRST_WITH_SIGNING_KEY: u32 = 3;
    /// First generation index (V5) that understands `GetSiteState`.
    pub const FIRST_WITH_SITE_STATE: u32 = 4;
    /// First generation index (V8) that understands `GetSigningKeyForPrefix`.
    pub const FIRST_WITH_PER_PREFIX_KEY: u32 = 7;

    /// Every request: the current delegate, or one of unknown generation.
    pub const ALL: Self = Self {
        known_sites: true,
        signing_key: true,
        site_state: true,
        per_prefix_key: true,
    };

    /// What the predecessor at generation index `generation` understands.
    pub fn of_generation(generation: u32) -> Self {
        Self {
            known_sites: generation >= Self::FIRST_WITH_KNOWN_SITES,
            signing_key: generation >= Self::FIRST_WITH_SIGNING_KEY,
            site_state: generation >= Self::FIRST_WITH_SITE_STATE,
            per_prefix_key: generation >= Self::FIRST_WITH_PER_PREFIX_KEY,
        }
    }
}

/// Why [`DeltaPredecessorIo::fetch_secrets`] could not establish an export.
///
/// Every variant means "the export is incomplete, retry later" — the library
/// records the predecessor `Unresponsive` and gives it no marker. Deliberately
/// carries no reply payload: a mis-routed `SigningKey` reply holds key material,
/// and this value is `Debug`-formatted into the migration report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError<E> {
    /// The transport itself failed.
    Transport(E),
    /// No reply to `request` within the transport's bound.
    NoReply(&'static str),
    /// `request` got a reply that does not answer it.
    UnexpectedReply(&'static str),
    /// `request` got an in-band error that is not one of the delegate's
    /// recognised "nothing stored" / "stored value unusable" answers.
    DelegateError {
        /// The request that was answered.
        request: &'static str,
        /// The delegate's error text.
        message: String,
    },
}

/// Whether `msg` is a signing-key-load answer that means "there is no usable
/// key here": absence, in either generation's wording, or a stored value that
/// is not a key. Both are stable facts about the predecessor's storage, so they
/// are answers, not failures to answer.
pub(super) fn is_no_usable_signing_key(msg: &str) -> bool {
    msg == correlation::ERR_NO_SIGNING_KEY
        || msg == correlation::ERR_NO_SIGNING_KEY_V1_V5
        || msg == correlation::ERR_STORED_KEY_BAD_LEN
}

impl<C: DeltaDelegateChannel> DeltaPredecessorIo<'_, C> {
    /// One export sub-request, as a definite answer or a [`FetchError`].
    async fn ask(
        &self,
        predecessor: &DelegateKey,
        request: DelegateRequest,
        name: &'static str,
    ) -> Result<DelegateResponse, FetchError<C::Error>> {
        self.channel
            .request(predecessor, request)
            .await
            .map_err(FetchError::Transport)?
            .ok_or(FetchError::NoReply(name))
    }
}

impl<C: DeltaDelegateChannel> PredecessorSecretsIo for DeltaPredecessorIo<'_, C> {
    type Error = FetchError<C::Error>;

    /// Cheap executability preflight: `GetPublicKey`.
    ///
    /// Chosen because it is the ONLY request every delegate generation back to V1
    /// understands. `GetKnownSites` (V3+) and `GetSigningKeyForPrefix` (V8+) would
    /// misreport a V1/V2 predecessor as unresponsive when it is merely older.
    ///
    /// Any reply counts as executed, INCLUDING [`DelegateResponse::Error`] — a
    /// delegate that answers "no signing key stored" has demonstrably run. Only
    /// silence is `Ok(false)`.
    async fn probe_executable(&mut self, predecessor: &DelegateKey) -> Result<bool, Self::Error> {
        Ok(self
            .channel
            .request(predecessor, DelegateRequest::GetPublicKey)
            .await
            .map_err(FetchError::Transport)?
            .is_some())
    }

    /// Reconstruct the predecessor's export, or `Err` if any part of it could
    /// not be established. See [`DeltaPredecessorIo`] for why a partial export
    /// must never be returned as a smaller `Ok`.
    ///
    /// Each sub-request's reply is classified as one of:
    ///
    /// * the value — contributes a pair;
    /// * a recognised "nothing usable stored" answer — contributes nothing, and
    ///   is a definite answer (absence, or a stored value the delegate itself
    ///   cannot parse, which no retry will change);
    /// * anything else — silence, a reply of the wrong kind, an unrecognised
    ///   error — fails the fetch with [`FetchError`].
    async fn fetch_secrets(
        &mut self,
        predecessor: &DelegateKey,
    ) -> Result<Vec<SecretPair>, Self::Error> {
        let capabilities = self.capabilities_of(predecessor);
        let mut pairs: Vec<SecretPair> = Vec::new();
        let mut prefixes: Vec<String> = self.extra_prefixes.clone();

        // 1. The known-sites list, as ONE pair (it is one delegate entry).
        //    Not sent to V1/V2, which cannot deserialize it.
        if capabilities.known_sites {
            const REQ: &str = "GetKnownSites";
            match self
                .ask(predecessor, DelegateRequest::GetKnownSites, REQ)
                .await?
            {
                DelegateResponse::KnownSites(records) => {
                    for record in &records {
                        if !record.is_tombstone() && !prefixes.contains(&record.prefix) {
                            prefixes.push(record.prefix.clone());
                        }
                    }
                    // Emit even an empty list only when it carries tombstones:
                    // an empty, tombstone-free list is genuinely "no data" and
                    // emitting it would make a data-free predecessor look
                    // data-bearing to the sticky-data rule.
                    if !records.is_empty() {
                        pairs.push((
                            SECRET_KNOWN_SITES.as_bytes().to_vec(),
                            encode_known_sites(&records),
                        ));
                    }
                }
                // The delegate answers an ABSENT list with `KnownSites([])`; its
                // only error is "the stored list does not decode", which is a
                // permanent fact about its storage. Failing the fetch on it
                // would withhold this predecessor's signing keys forever, so
                // proceed without the list (`extra_prefixes` still drives the
                // per-site probes below).
                DelegateResponse::Error(message)
                    if message.starts_with(correlation::ERR_KNOWN_SITES_DECODE_PREFIX) => {}
                DelegateResponse::Error(message) => {
                    return Err(FetchError::DelegateError {
                        request: REQ,
                        message,
                    })
                }
                _ => return Err(FetchError::UnexpectedReply(REQ)),
            }
        }

        // 2. The legacy single-slot signing key. Not sent to V1–V3, which
        //    had no request to read it.
        if capabilities.signing_key {
            const REQ: &str = "GetSigningKey";
            match self
                .ask(predecessor, DelegateRequest::GetSigningKey, REQ)
                .await?
            {
                DelegateResponse::SigningKey(bytes) => {
                    if !bytes.is_empty() && bytes != super::old_copies::BLANK_KEY {
                        pairs.push((SECRET_SIGNING_KEY_LEGACY.as_bytes().to_vec(), bytes));
                    }
                }
                DelegateResponse::Error(message) if is_no_usable_signing_key(&message) => {}
                DelegateResponse::Error(message) => {
                    return Err(FetchError::DelegateError {
                        request: REQ,
                        message,
                    })
                }
                _ => return Err(FetchError::UnexpectedReply(REQ)),
            }
        }

        // 3. Per-site signing keys and state backups.
        //
        // Replies are attributed by their CONTENT, never by the request they
        // are assumed to answer. A `SigningKey` reply names no prefix, and two
        // real senders can put a differently-owned key on this await: the
        // delegate's own legacy-single-slot fallback (a sequential fact of the
        // shipped WASM), and a mis-correlated reply to one of the concurrent
        // sweep's probes. Slotting such bytes under the PROBED prefix wrote
        // another site's key into `delta:signing_key:{probed}` — permanent
        // wrong-key corruption once never-clobber seals it. Deriving the slot
        // from the key bytes makes every genuine key land under its true
        // prefix no matter which request its reply actually answered. (A key
        // whose true owner was thereby not probed loses nothing either: the
        // same reply falls through to the sweep's `SigningKey` arm, which
        // re-stores it content-addressed as well.)
        for prefix in &prefixes {
            // Not sent to V1–V7, which predate it (their keys live in the
            // legacy single slot read above).
            if capabilities.per_prefix_key {
                const REQ: &str = "GetSigningKeyForPrefix";
                match self
                    .ask(
                        predecessor,
                        DelegateRequest::GetSigningKeyForPrefix {
                            prefix: prefix.clone(),
                        },
                        REQ,
                    )
                    .await?
                {
                    DelegateResponse::SigningKey(bytes) => {
                        // Bytes that are not an Ed25519 seed are a corrupt
                        // stored value: an answer, but nothing to import.
                        if let Some(derived) = signing_key_site(&bytes, prefix) {
                            let slot = per_prefix_signing_key(&derived).into_bytes();
                            // Distinct probes can surface the same key (the
                            // fallback serves it for every keyless prefix);
                            // emit it once.
                            if !pairs.iter().any(|(key, _)| *key == slot) {
                                pairs.push((slot, bytes));
                            }
                        }
                    }
                    DelegateResponse::Error(message) if is_no_usable_signing_key(&message) => {}
                    DelegateResponse::Error(message) => {
                        return Err(FetchError::DelegateError {
                            request: REQ,
                            message,
                        })
                    }
                    _ => return Err(FetchError::UnexpectedReply(REQ)),
                }
            }

            // Not sent to V1–V4, which predate site-state backups.
            if capabilities.site_state {
                const REQ: &str = "GetSiteState";
                match self
                    .ask(
                        predecessor,
                        DelegateRequest::GetSiteState {
                            prefix: prefix.clone(),
                        },
                        REQ,
                    )
                    .await?
                {
                    // A `SiteState` reply DOES echo its prefix; trust the
                    // echo, not the request. (The wasm registry already
                    // rejects a mismatched echo, so there the two always
                    // agree; a non-wasm channel gets the same attribution
                    // safety from this.)
                    DelegateResponse::SiteState {
                        prefix: echoed,
                        state_bytes,
                    } => {
                        if !state_bytes.is_empty() {
                            let slot = site_state_key(&echoed).into_bytes();
                            if !pairs.iter().any(|(key, _)| *key == slot) {
                                pairs.push((slot, state_bytes));
                            }
                        }
                    }
                    // Absence names its prefix, so only absence of THIS
                    // prefix's backup is an answer about it.
                    DelegateResponse::Error(message)
                        if correlation::is_no_backup_error_for(&message, prefix) => {}
                    DelegateResponse::Error(message) => {
                        return Err(FetchError::DelegateError {
                            request: REQ,
                            message,
                        })
                    }
                    _ => return Err(FetchError::UnexpectedReply(REQ)),
                }
            }
        }

        Ok(pairs)
    }
}

/// The delegate's per-site signing-key slot name for `prefix`.
pub fn per_prefix_signing_key(prefix: &str) -> String {
    format!("{SECRET_SIGNING_KEY_PREFIX}{prefix}")
}

/// The site prefix `key_bytes` ACTUALLY belongs to, derived from its public
/// half. `None` if the bytes are not a 32-byte Ed25519 seed, or if the slot was
/// cleared (see [`super::old_copies`]).
///
/// A site's identity IS its keypair (`prefix = base58(pubkey)[..10]`), so a
/// signing key carries its own attribution. That is the module's defence
/// against every form of mis-labelled key: the delegate's `SigningKey` reply
/// names no prefix, the reply stream carries no request ids, and the real
/// delegate's `load_signing_key` even FALLS BACK to the legacy single slot —
/// so the reply to `GetSigningKeyForPrefix { p }` can legitimately carry a
/// different site's key. Trusting the request's prefix would write that key
/// under `delta:signing_key:p`, permanently (never-clobber) breaking the site;
/// deriving the prefix from the key bytes makes a wrong-slot write impossible
/// regardless of which request a reply actually answered.
pub fn signing_key_prefix(key_bytes: &[u8]) -> Option<String> {
    let arr: [u8; 32] = key_bytes.try_into().ok()?;
    if arr == super::old_copies::BLANK_KEY {
        return None;
    }
    let sk = ed25519_dalek::SigningKey::from_bytes(&arr);
    Some(delta_core::pubkey_to_prefix(&sk.verifying_key()))
}

/// The site that `key_bytes` belongs to, when they may be the key of the one at
/// `address`. A second-format site has the same kind of key as a first-format
/// one, so the bytes alone name two sites. This asks which of them was meant.
pub fn signing_key_site(key_bytes: &[u8], address: &str) -> Option<String> {
    if let Some(site) = super::second_format::address(address) {
        let secret = key_bytes.try_into().ok()?;
        if super::second_format::site_of_secret(secret) == Ok(site) {
            return Some(address.to_string());
        }
    }
    signing_key_prefix(key_bytes)
}

/// The delegate's state-backup slot name for `prefix`.
pub fn site_state_key(prefix: &str) -> String {
    format!("{SECRET_SITE_STATE_PREFIX}{prefix}")
}

/// CBOR-encode a known-sites list for transport as one opaque secret value.
pub fn encode_known_sites(records: &[KnownSiteRecord]) -> Vec<u8> {
    let mut buf = Vec::new();
    ciborium::ser::into_writer(records, &mut buf).expect("CBOR known sites");
    buf
}

/// Decode a known-sites list produced by [`encode_known_sites`].
pub fn decode_known_sites(bytes: &[u8]) -> Option<Vec<KnownSiteRecord>> {
    ciborium::de::from_reader(bytes).ok()
}

// ---------------------------------------------------------------------------
// The known-sites read-merge-write
// ---------------------------------------------------------------------------

/// Merge a predecessor's known-sites list into the successor's, never-clobber.
///
/// This is constraint 2 of the module docs, and the specific reason a raw pair
/// copy cannot be used for Delta. `StoreKnownSites` REPLACES the delegate's whole
/// list, so writing the predecessor's list verbatim would delete every site the
/// user created on the successor. The mirror-image bug — measured in another
/// adopter — HID keys by skipping an index; here the same shape would DELETE
/// sites by overwriting a list.
///
/// Rules, in priority order:
///
/// 1. **The successor's own record for a prefix always wins** (never-clobber, at
///    record granularity). This is what makes union's newest-wins guarantee hold.
/// 2. A predecessor record for a prefix the successor has never seen is ADDED.
///    This is what carries a site forward across a re-key.
/// 3. A tombstone is a removal and is preserved as such — it is never converted
///    into a live site by the merge, in either direction. A prefix the successor
///    tombstoned stays tombstoned even if the predecessor still holds a live
///    record for it, so a union cannot resurrect a site removed in the tombstone
///    era (delegate V3+).
///
/// Ordering is deterministic (by prefix) so the result does not depend on map
/// iteration order — the merge is run once per predecessor and must be
/// reproducible for the differential test to be meaningful.
pub fn merge_known_sites(
    successor: &[KnownSiteRecord],
    predecessor: &[KnownSiteRecord],
) -> Vec<KnownSiteRecord> {
    let mut merged: BTreeMap<String, KnownSiteRecord> = BTreeMap::new();
    // Rule 1 + 3: the successor is authoritative for every prefix it knows,
    // whether as a live record or as a tombstone.
    for record in successor {
        merged.insert(record.prefix.clone(), record.clone());
    }
    // Rule 2: add only prefixes the successor has never seen at all.
    for record in predecessor {
        merged
            .entry(record.prefix.clone())
            .or_insert_with(|| record.clone());
    }
    merged.into_values().collect()
}

/// The comparable content of one known-sites record.
///
/// `KnownSiteRecord` deliberately does NOT derive `PartialEq`, and this module
/// must not add one: the derive lives in `delta-core`, which BOTH the contract
/// and the delegate WASM depend on, so touching it risks changing the delegate
/// bytes — and a changed delegate re-keys it, destroying the very secrets this
/// module migrates. Comparing a projection keeps the whole adoption inside
/// `ui/`. (`site_sets_match` is also order-independent, which a derived
/// `Vec::eq` would not be — the delegate returns its list in storage order.)
fn site_fields(record: &KnownSiteRecord) -> (String, bool, Option<String>) {
    (
        record.name.clone(),
        record.is_owner,
        record.contract_key_b58.clone(),
    )
}

/// Whether two known-sites lists describe the same set of sites, ignoring order.
fn site_sets_match(a: &[KnownSiteRecord], b: &[KnownSiteRecord]) -> bool {
    let index = |records: &[KnownSiteRecord]| -> BTreeMap<String, (String, bool, Option<String>)> {
        records
            .iter()
            .map(|r| (r.prefix.clone(), site_fields(r)))
            .collect()
    };
    index(a) == index(b)
}

// ---------------------------------------------------------------------------
// Successor side: the app's own import path
// ---------------------------------------------------------------------------

/// Errors from the successor-side writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteError {
    /// The delegate did not acknowledge a store request within the bound.
    NoAck(&'static str),
    /// The delegate replied with an error.
    Delegate(String),
    /// The transport failed.
    Transport(String),
    /// The marker store failed.
    Marker(String),
    /// A recovered value was not the shape its key implies.
    Malformed(&'static str),
}

impl core::fmt::Display for WriteError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::NoAck(what) => write!(f, "no acknowledgement for {what}"),
            Self::Delegate(e) => write!(f, "delegate error: {e}"),
            Self::Transport(e) => write!(f, "transport error: {e}"),
            Self::Marker(e) => write!(f, "marker store error: {e}"),
            Self::Malformed(what) => write!(f, "malformed recovered {what}"),
        }
    }
}

/// V11. Once the current delegate has a site list, the live records of earlier
/// delegates count only from this generation on. It is not simply the newest,
/// because V12 was current for so short a time that many nodes never had it.
/// Move it only to a generation that has been current for months.
pub const LIVE_RECORDS_FROM: u32 = 10;

/// Delta's own import path, as the library's successor writer.
///
/// Every arm is **never-clobber**: it reads the successor's current value first
/// and returns [`ItemWrite::AlreadyAuthoritative`] rather than overwriting. That
/// is not a stylistic choice — under
/// [`SecretSelectionPolicy::UnionAllGenerations`] the library's newest-wins
/// guarantee holds ONLY because this writer declines a key the successor already
/// has. An overwriting writer would install the OLDEST generation's value and
/// still report cleanly.
///
/// Writes are **write-through, not buffered**: each arm awaits the delegate's own
/// acknowledgement (`KeyStored` / `SitesStored` / `SiteStateStored`) before
/// answering [`ItemWrite::Written`]. That is what makes
/// [`SuccessorSecretsIo::flush_predecessor`]'s default no-op honest here, and it
/// sidesteps the buffering-writer hazard the 0.5.0 flush contract exists for.
pub struct DeltaSuccessorIo<'a, C: DeltaDelegateChannel, M: MigrationMarkerStore> {
    channel: &'a C,
    markers: &'a mut M,
    successor: DelegateKey,
    newest_generation: Option<u32>,
    /// Every known-sites contribution this RUN has already merged toward the
    /// successor, accumulated across predecessors.
    ///
    /// The read half of the read-merge-write cannot be trusted to be fresh:
    /// its `GetKnownSites` await can be resolved by a mis-correlated reply
    /// whose snapshot predates this run's own previous `StoreKnownSites` (the
    /// concurrent sweep reads the same delegate). Since `StoreKnownSites`
    /// REPLACES the whole list, merging against such a stale base would roll
    /// an earlier generation's sites back off the delegate. Folding this
    /// accumulator into every base makes the run's merges MONOTONE: a stale
    /// read can no longer unwind them. (What it does NOT defend: a stale base
    /// missing a concurrent USER change — that read-modify-write race predates
    /// this module, sits outside the migration's own writes, and tombstone
    /// precedence in `merge_known_sites` bounds it for removals.)
    contributed_sites: Vec<KnownSiteRecord>,
}

impl<'a, C: DeltaDelegateChannel, M: MigrationMarkerStore> DeltaSuccessorIo<'a, C, M> {
    /// Write into `successor` over `channel`, recording markers in `markers`.
    ///
    /// `newest_generation` is the highest generation in the lineage — the
    /// delegate immediately preceding the current one. It gates which
    /// generations may contribute LIVE known-sites records; see
    /// [`Self::accepts_site_records_from`].
    pub fn new(
        channel: &'a C,
        markers: &'a mut M,
        successor: DelegateKey,
        newest_generation: Option<u32>,
    ) -> Self {
        Self {
            channel,
            markers,
            successor,
            newest_generation,
            contributed_sites: Vec::new(),
        }
    }

    /// Whether LIVE known-sites records from `generation` may be unioned in.
    ///
    /// Those from [`LIVE_RECORDS_FROM`] on are, and the sweep has the same rule
    /// ("generation-aware reconciliation" in `super::delegate`). The reason is
    /// specific and load-bearing:
    ///
    /// * These predecessors are POST-TOMBSTONE (the convention has existed
    ///   since delegate V3), so a site removed while one was current is recorded
    ///   there as a TOMBSTONE, never as a live record. The walk asks the newest
    ///   first, and the first record of a site wins, so a removal under V12
    ///   beats V11's live record.
    /// * An OLDER predecessor can hold a FROZEN live record for a site removed
    ///   later, because a pre-tombstone removal deleted the record only from the
    ///   delegate that was current at removal time. Unioning those WOULD
    ///   resurrect a site the user deleted.
    ///
    /// This is the one place [`SecretSelectionPolicy::UnionAllGenerations`] needs
    /// narrowing for Delta. The policy stays Union — it is what stops the walk
    /// halting at a silent predecessor, and it is what recovers SIGNING KEYS from
    /// every generation, which is the data whose loss is unrecoverable. Only the
    /// site LIST, which is the one entry with delete-by-absence semantics, is
    /// restricted. Tombstones are accepted from every generation, since they can
    /// only ever remove.
    fn accepts_site_records_from(&self, generation: u32) -> bool {
        self.newest_generation
            .is_none_or(|newest| generation >= newest.min(LIVE_RECORDS_FROM))
    }

    /// Ask the successor for a value, mapping transport failure to [`WriteError`].
    async fn ask(
        &mut self,
        request: DelegateRequest,
    ) -> Result<Option<DelegateResponse>, WriteError> {
        self.channel
            .request(&self.successor, request)
            .await
            .map_err(|e| WriteError::Transport(format!("{e:?}")))
    }

    /// Whether the successor already holds **`prefix`'s own** signing key.
    ///
    /// `true` requires the reply's key bytes to DERIVE `prefix` (see
    /// [`signing_key_prefix`]). A non-empty `SigningKey` reply carrying some
    /// other site's key is answered `false`, because it is one of two things,
    /// and "the successor holds p's key" is neither:
    ///
    /// * the delegate's legacy-single-slot FALLBACK (no per-prefix key is
    ///   stored, so importing one is exactly right — per-prefix wins over
    ///   legacy in the delegate's own `select_key_bytes`); or
    /// * a MIS-CORRELATED reply to a concurrent sweep probe for another
    ///   prefix (`SigningKey` carries no prefix, so the reply registry cannot
    ///   reject it). Answering `true` here was the false-`AlreadyAuthoritative`
    ///   data loss: p's key never imported, report clean.
    ///
    /// Answering `false` on a mis-correlated reply is safe even when the
    /// successor DOES hold p's key: the import that follows writes bytes that
    /// [`Self::import_signing_key`] has validated derive to p, and p's key is
    /// the same keypair wherever it is held, so the write is an idempotent
    /// re-store — or a repair, if a wrong key ever landed under p.
    async fn has_signing_key(&mut self, prefix: &str) -> Result<bool, WriteError> {
        let reply = self
            .ask(DelegateRequest::GetSigningKeyForPrefix {
                prefix: prefix.to_string(),
            })
            .await?;
        match reply {
            Some(DelegateResponse::SigningKey(ref bytes)) => {
                Ok(signing_key_site(bytes, prefix).is_some_and(|derived| derived == prefix))
            }
            // The delegate reports a missing key as an error, so this is the
            // legitimate "successor lacks it, import it" answer.
            Some(DelegateResponse::Error(_)) => Ok(false),
            // Silence is NOT absence. Answering `false` here would import over
            // a key we simply failed to read; never-clobber then seals the
            // wrong key in permanently, and the report still reads `Imported`.
            None => Err(WriteError::NoAck("GetSigningKeyForPrefix")),
            // Any other reply kind means the correlation matched something
            // that was not our answer -- never act on it.
            Some(_) => Err(WriteError::NoAck("GetSigningKeyForPrefix")),
        }
    }

    /// Store a signing key for `prefix`, awaiting the delegate's ack.
    async fn put_signing_key(
        &mut self,
        prefix: &str,
        key_bytes: Vec<u8>,
    ) -> Result<(), WriteError> {
        match self
            .ask(DelegateRequest::StoreSigningKey {
                key_bytes,
                prefix: Some(prefix.to_string()),
            })
            .await?
        {
            Some(DelegateResponse::KeyStored) => Ok(()),
            Some(DelegateResponse::Error(e)) => Err(WriteError::Delegate(e)),
            _ => Err(WriteError::NoAck("StoreSigningKey")),
        }
    }
}

impl<C: DeltaDelegateChannel, M: MigrationMarkerStore> SuccessorSecretsIo
    for DeltaSuccessorIo<'_, C, M>
{
    type Error = WriteError;

    async fn migration_marker(
        &mut self,
        query: &MarkerQuery<'_>,
    ) -> Result<Option<MigrationMarker>, Self::Error> {
        self.markers
            .load(query.predecessor)
            .map_err(|e| WriteError::Marker(format!("{e:?}")))
    }

    async fn record_marker(
        &mut self,
        predecessor: &DelegateKey,
        marker: MigrationMarker,
    ) -> Result<(), Self::Error> {
        // Durable on return: `MigrationMarkerStore::store` is specified to
        // persist synchronously and is NOT routed through the item path.
        self.markers
            .store(predecessor, marker)
            .map_err(|e| WriteError::Marker(format!("{e:?}")))
    }

    async fn write_secret(&mut self, item: &RecoveredSecret<'_>) -> ItemWrite<Self::Error> {
        let Ok(key) = core::str::from_utf8(item.key) else {
            // Not one of Delta's keys at all. Nothing to import, and it is not a
            // failure: the successor's (empty) state stands.
            return ItemWrite::AlreadyAuthoritative;
        };

        // --- the known-sites LIST: read-merge-write, never a verbatim copy ---
        if key == SECRET_KNOWN_SITES {
            let Some(incoming) = decode_known_sites(item.value) else {
                // A value we cannot parse will never become parseable.
                return ItemWrite::permanent(WriteError::Malformed("known_sites"));
            };
            // Generation gate: an OLDER predecessor may contribute only its
            // TOMBSTONES (which can only remove), never its live records (which
            // could resurrect a pre-tombstone-era removal). See
            // `accepts_site_records_from`.
            let contributions: Vec<KnownSiteRecord> =
                if self.accepts_site_records_from(item.generation) {
                    incoming
                } else {
                    incoming.into_iter().filter(|r| r.is_tombstone()).collect()
                };
            // A genuinely empty successor answers `KnownSites([])` -- the
            // delegate returns an empty vec when the secret is absent, and
            // `Error` only when stored bytes fail to deserialize. So silence
            // and errors NEVER legitimately mean "no sites", and must not be
            // read as an empty base: the merge below feeds `StoreKnownSites`,
            // which REPLACES the whole list, so one 10s timeout would drop
            // every site the user created on the successor. Retry instead.
            let current = match self.ask(DelegateRequest::GetKnownSites).await {
                Ok(Some(DelegateResponse::KnownSites(records))) => records,
                Ok(Some(DelegateResponse::Error(e))) => {
                    return ItemWrite::retryable(WriteError::Delegate(e))
                }
                Ok(_) => return ItemWrite::retryable(WriteError::NoAck("GetKnownSites")),
                Err(e) => return ItemWrite::retryable(e),
            };
            // Fold in what this run already merged, so a stale read cannot
            // roll an earlier generation's sites back off the delegate (see
            // `contributed_sites`). `current` keeps precedence: a genuinely
            // newer successor record or tombstone still wins.
            let base = merge_known_sites(&current, &self.contributed_sites);
            let merged = merge_known_sites(&base, &contributions);
            // Record BEFORE the store: newer generations were merged first, so
            // first-wins accumulation preserves newest-wins, and remembering a
            // contribution whose store then fails only means a later merge
            // re-asserts it — the write is what a retry re-runs anyway.
            self.contributed_sites = merge_known_sites(&self.contributed_sites, &contributions);
            if site_sets_match(&merged, &current) {
                // Every site the predecessor knows is already represented.
                return ItemWrite::AlreadyAuthoritative;
            }
            return match self
                .ask(DelegateRequest::StoreKnownSites { sites: merged })
                .await
            {
                Ok(Some(DelegateResponse::SitesStored)) => ItemWrite::Written,
                Ok(Some(DelegateResponse::Error(e))) => {
                    ItemWrite::retryable(WriteError::Delegate(e))
                }
                Ok(_) => ItemWrite::retryable(WriteError::NoAck("StoreKnownSites")),
                Err(e) => ItemWrite::retryable(e),
            };
        }

        // --- per-site signing keys ---
        if let Some(prefix) = key.strip_prefix(SECRET_SIGNING_KEY_PREFIX) {
            return self
                .import_signing_key(prefix.to_string(), item.value.to_vec())
                .await;
        }

        // --- the legacy single-slot signing key: re-derive its real prefix ---
        //
        // The legacy slot records no prefix, so a raw pair copy would land it
        // in the successor's legacy slot where it could later sign ANOTHER
        // site's content (the cross-site mis-sign
        // `super::delegate::signing_target` exists to prevent). Re-deriving
        // the prefix routes it to the correct per-site slot instead. This is
        // precisely the kind of app-level knowledge the 0.5.0 writer seam
        // exists to preserve.
        if key == SECRET_SIGNING_KEY_LEGACY {
            let Some(prefix) = signing_key_prefix(item.value) else {
                return ItemWrite::permanent(WriteError::Malformed("signing key"));
            };
            return self.import_signing_key(prefix, item.value.to_vec()).await;
        }

        // --- per-site state backups ---
        if let Some(prefix) = key.strip_prefix(SECRET_SITE_STATE_PREFIX) {
            let prefix = prefix.to_string();
            let existing = match self
                .ask(DelegateRequest::GetSiteState {
                    prefix: prefix.clone(),
                })
                .await
            {
                // Only a reply that ECHOES our prefix says anything about our
                // backup; one for another prefix is a mis-correlated answer to
                // a concurrent sweep probe. Reading it as "we already have a
                // backup" silently skipped importing the predecessor's — which,
                // if the network copy is gone, was the user's only one.
                Ok(Some(DelegateResponse::SiteState {
                    prefix: ref echoed,
                    ref state_bytes,
                })) if *echoed == prefix => !state_bytes.is_empty(),
                Ok(Some(DelegateResponse::SiteState { .. })) => {
                    return ItemWrite::retryable(WriteError::NoAck("GetSiteState"))
                }
                // Unlike GetKnownSites, absence here IS reported as an error
                // ("no backed-up state for site {prefix}"), so THAT error is
                // the legitimate "successor has no backup" answer and must let
                // the import proceed. It names its prefix — frozen in the
                // deployed WASM, pinned to the delegate source by test — so
                // absence is attributable; any OTHER error is not an answer
                // about this prefix's backup, and treating it as absence would
                // let an older predecessor backup replace a fresher successor
                // one. Silence must not pass either: a timeout is not absence.
                Ok(Some(DelegateResponse::Error(ref e)))
                    if correlation::is_no_backup_error_for(e, &prefix) =>
                {
                    false
                }
                Ok(Some(DelegateResponse::Error(e))) => {
                    return ItemWrite::retryable(WriteError::Delegate(e))
                }
                Ok(None) => return ItemWrite::retryable(WriteError::NoAck("GetSiteState")),
                Ok(_) => return ItemWrite::retryable(WriteError::NoAck("GetSiteState")),
                Err(e) => return ItemWrite::retryable(e),
            };
            if existing {
                // The successor's own backup is fresher by construction (it is
                // written from live state on every reconcile).
                return ItemWrite::AlreadyAuthoritative;
            }
            return match self
                .ask(DelegateRequest::StoreSiteState {
                    prefix,
                    state_bytes: item.value.to_vec(),
                })
                .await
            {
                Ok(Some(DelegateResponse::SiteStateStored)) => ItemWrite::Written,
                Ok(Some(DelegateResponse::Error(e))) => {
                    ItemWrite::retryable(WriteError::Delegate(e))
                }
                Ok(_) => ItemWrite::retryable(WriteError::NoAck("StoreSiteState")),
                Err(e) => ItemWrite::retryable(e),
            };
        }

        // An unrecognized key: not Delta's to copy. Complete and correct.
        ItemWrite::AlreadyAuthoritative
    }
}

impl<C: DeltaDelegateChannel, M: MigrationMarkerStore> DeltaSuccessorIo<'_, C, M> {
    /// Never-clobber import of one per-site signing key.
    async fn import_signing_key(
        &mut self,
        prefix: String,
        key_bytes: Vec<u8>,
    ) -> ItemWrite<WriteError> {
        // The last write gate: a key may only ever be stored under the prefix
        // it derives (see `signing_key_prefix`). Every current caller supplies
        // a derived prefix, so this is defence in depth against a future
        // caller trusting a request-side label again; the verdict is stable
        // across versions (the keypair IS the site identity), hence permanent.
        match signing_key_site(&key_bytes, &prefix) {
            Some(derived) if derived == prefix => {}
            _ => return ItemWrite::permanent(WriteError::Malformed("signing key")),
        }
        match self.has_signing_key(&prefix).await {
            // Never-clobber: the successor's key for this site stands.
            Ok(true) => ItemWrite::AlreadyAuthoritative,
            Ok(false) => match self.put_signing_key(&prefix, key_bytes).await {
                Ok(()) => ItemWrite::Written,
                Err(e) => ItemWrite::retryable(e),
            },
            Err(e) => ItemWrite::retryable(e),
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// The policy Delta migrates under.
///
/// [`SecretSelectionPolicy::UnionAllGenerations`], because the default
/// (`NewestSnapshotWins`) halts the walk at the first predecessor that answers
/// silently, and silence is the ORDINARY case here: any predecessor the reached
/// node never registered is indistinguishable from a broken one, and a timed-out
/// export sub-request fails that predecessor's whole fetch (see
/// [`DeltaPredecessorIo`]). Halting there would strand every older generation's
/// keys — the freenet/river#204 failure this policy exists for.
///
/// The [`UnionAck`] acknowledges both hazards: union resurrects delete-by-absence
/// data (bounded for Delta by the tombstone convention — see the module docs),
/// and withholding is run-scoped (freenet-migrate#15, not covered here).
pub fn delta_secret_policy() -> SecretSelectionPolicy {
    SecretSelectionPolicy::UnionAllGenerations(
        UnionAck::i_understand_union_resurrects_deleted_by_absence_secrets(),
    )
}

/// Run the delegate secret migration for `successor` over `predecessors`.
///
/// `predecessors` is the lineage OLDEST-FIRST (the order `legacy_delegates.toml`
/// is authored in); the library walks it newest-first itself.
pub async fn run_delegate_migration<C: DeltaDelegateChannel, M: MigrationMarkerStore>(
    channel: &C,
    markers: &mut M,
    successor: DelegateKey,
    predecessors: &[DelegateLineageEntry],
    extra_prefixes: Vec<String>,
) -> DelegateMigrationReport {
    // `migrate_delegate_secrets` holds the writer and the reader as two
    // simultaneous `&mut` borrows and both need the transport, which is why
    // `DeltaDelegateChannel::request` takes `&self`: the shared `&C` can sit in
    // both without conflict.
    let newest_generation = predecessors.iter().map(|e| e.generation).max();
    let mut reader = DeltaPredecessorIo::new(channel, extra_prefixes, predecessors);
    let mut writer = DeltaSuccessorIo::new(channel, markers, successor, newest_generation);
    freenet_migrate::migrate_delegate_secrets(
        &mut writer,
        &mut reader,
        predecessors,
        MigrationAuthorization::app_author_ack(),
        delta_secret_policy(),
    )
    .await
}

/// Tells `done` about each predecessor at the moment the walk is through with it.
/// The walk as a whole takes minutes, because it waits 10 s for every generation
/// that the node does not have.
pub struct TellDone<M, F> {
    pub markers: M,
    pub done: F,
}

impl<M: MigrationMarkerStore, F: FnMut(&DelegateKey)> MigrationMarkerStore for TellDone<M, F> {
    type Error = M::Error;

    fn load(&self, predecessor: &DelegateKey) -> Result<Option<MigrationMarker>, Self::Error> {
        self.markers.load(predecessor)
    }

    fn store(
        &mut self,
        predecessor: &DelegateKey,
        marker: MigrationMarker,
    ) -> Result<(), Self::Error> {
        self.markers.store(predecessor, marker)?;
        if matches!(marker, MigrationMarker::Done { .. }) {
            (self.done)(predecessor);
        }
        Ok(())
    }
}

/// Whether `report` represents a clean secret-migration pass that may seal
/// page-load completion (paired with a live post-walk current-delegate ping).
///
/// `observed_legacy_mask` is the bitmask of legacy generation indices (bit `g`
/// for generation `g < 64`) from which `handle_delegate_response` received a
/// real reply this page load. If `SECRET_MIGRATION` timed out on a generation
/// that `LEGACY_SWEEP` already proved is installed on this node, we refuse to
/// seal so a reconnect can retry that generation's export.
///
/// Every [`PredecessorMigration`] variant is matched explicitly so any future
/// variant cannot silently seal:
/// - `Imported`, `NoData`, `AlreadyMigrated`, `Superseded`: settled.
/// - `Unresponsive { error: None, generation, .. }`: the predecessor's
///   `probe_executable` preflight returned `Ok(false)` (silence), which is the
///   normal outcome on a real network node for every historical generation
///   never installed there — EXCEPT if `observed_legacy_mask` proves that
///   generation IS installed, in which case silence was transient congestion
///   and must NOT seal. (Callers also pair this check with a live post-walk
///   ping to the current delegate and timer-drift detection so half-open
///   sockets and OS sleep cannot falsely seal.)
/// - `Unresponsive { error: Some(_), .. }`: an executable predecessor failed a
///   fetch or transport round-trip; retryable, must NOT seal.
/// - `WriterUnavailable { .. }`: successor writer failed; must NOT seal.
/// - `Incomplete { tally, failure, .. }`: may seal only when no item failed or
///   was withheld (`!tally.retry_may_help()`) and any `failure` was a permanent
///   per-item rejection (`WriterStage::Item`), not a flush/marker failure.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub fn report_may_seal_page_load(
    report: &DelegateMigrationReport,
    observed_legacy_mask: u64,
) -> bool {
    use freenet_migrate::{PredecessorMigration, WriterStage};
    report.predecessors.iter().all(|p| match p {
        PredecessorMigration::Imported { .. }
        | PredecessorMigration::NoData { .. }
        | PredecessorMigration::AlreadyMigrated { .. }
        | PredecessorMigration::Superseded { .. } => true,
        PredecessorMigration::Unresponsive {
            error: None,
            generation,
            ..
        } => {
            let bit = 1u64.checked_shl(*generation).unwrap_or(0);
            (observed_legacy_mask & bit) == 0
        }
        PredecessorMigration::Unresponsive { error: Some(_), .. }
        | PredecessorMigration::WriterUnavailable { .. } => false,
        PredecessorMigration::Incomplete { tally, failure, .. } => {
            !tally.retry_may_help()
                && failure
                    .as_ref()
                    .is_none_or(|f| matches!(f.stage, WriterStage::Item))
        }
    })
}

/// Build the library's lineage from Delta's generated `LEGACY_DELEGATES` table.
///
/// The table is `(delegate_key, code_hash)` OLDEST-FIRST, so the slice index is
/// the generation — the same convention `super::operations::legacy_lineage_newest_first`
/// uses for contracts. `irregular_key` is `false` because Delta's build script
/// already validates `delegate_key == BLAKE3(code_hash)` at compile time for
/// every row (a typo in `legacy_delegates.toml` fails the build), so no row is
/// trusted as-recorded the way River's V1/V2 are.
pub fn delta_delegate_lineage(table: &[([u8; 32], [u8; 32])]) -> Vec<DelegateLineageEntry> {
    table
        .iter()
        .enumerate()
        .map(
            |(generation, (delegate_key, code_hash))| DelegateLineageEntry {
                generation: generation as u32,
                code_hash: *code_hash,
                delegate_key: *delegate_key,
                irregular_key: false,
                note: "delta legacy delegate",
            },
        )
        .collect()
}

// ---------------------------------------------------------------------------
// Reply correlation (the host-testable core of the production transport)
// ---------------------------------------------------------------------------

/// Correlates delegate replies with in-flight migration round-trips.
///
/// Delta's delegate protocol carries NO request id, and adding one would change
/// the delegate WASM — the exact re-key this migration exists to survive. So a
/// reply can be matched to a request only by (delegate key, reply shape, and
/// whatever identity the reply itself carries).
///
/// Kind-matching alone is NOT sound: the shipped sweep in `super::delegate`
/// runs CONCURRENTLY from the same trigger and sends the SAME request kinds to
/// the SAME delegates (`fire_legacy_migration`,
/// `migrate_per_prefix_signing_key`, `request_site_state_backup`, plus the
/// stores its response arms issue). Mutual exclusion is not achievable either:
/// the migration's own replies deliberately FALL THROUGH into those sweep arms
/// (see `handle_delegate_response`), and the arms respond by sending more
/// same-kind requests, so sweep traffic during the migration is guaranteed by
/// design. So EVERY request to a delegate parks a slot, also those whose reply
/// nothing awaits, and the oldest slot that fits takes a reply. That is right
/// as long as a delegate answers in order, which the node does. Otherwise one
/// stray "no signing key" would shift all later answers by one: each request of
/// `old_copies` would get the answer to the one before it.
///
/// A request that gets no reply, or a reply after its timeout, can still cause
/// such a shift for a while. The registry therefore accepts a reply for a slot
/// only when it is consistent with the request, and every decision the adapter
/// derives from a reply that carries no identity of its own is made safe under
/// mis-correlation at the point of decision (see
/// [`DeltaSuccessorIo::has_signing_key`] and
/// [`DeltaPredecessorIo::fetch_secrets`]).
///
/// This module is compiled on every target so those rules are testable on the
/// host; only the browser glue (timers, sends) lives in `wasm_transport`.
///
/// [`DeltaSuccessorIo::has_signing_key`]: super::DeltaSuccessorIo
/// [`DeltaPredecessorIo::fetch_secrets`]: super::DeltaPredecessorIo
pub mod correlation {
    use super::{DelegateRequest, DelegateResponse};
    use freenet_stdlib::prelude::DelegateKey;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::task::{Context, Poll, Waker};

    /// The reply shape a request expects.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum ReplyKind {
        /// `GetPublicKey` → `PublicKey`.
        PublicKey,
        /// `GetSigningKey` / `GetSigningKeyForPrefix` → `SigningKey`.
        SigningKey,
        /// `GetKnownSites` → `KnownSites`.
        KnownSites,
        /// `GetSiteState` → `SiteState`.
        SiteState,
        /// `StoreSigningKey` → `KeyStored`.
        KeyStored,
        /// `StoreKnownSites` → `SitesStored`.
        SitesStored,
        /// `StoreSiteState` → `SiteStateStored`.
        SiteStateStored,
        /// `SignPage`, `SignPageDeletion` and `SignConfig` → what was signed.
        Signed,
    }

    /// What a pending request will accept as its answer.
    #[derive(Clone, Debug)]
    pub struct Expectation {
        kind: ReplyKind,
        /// The prefix the request named, for requests that name one. Used to
        /// validate the echo in a `SiteState` reply and the prefix embedded in
        /// the delegate's site-state absence error. Deliberately NOT used to
        /// gate `SigningKey` replies: the delegate legitimately answers
        /// `GetSigningKeyForPrefix { p }` with its LEGACY single-slot key (a
        /// different site's key) when no per-prefix key is stored, so a
        /// prefix-mismatched `SigningKey` reply can be a genuine answer. Those
        /// are validated where the DECISION is made instead.
        prefix: Option<String>,
    }

    impl Expectation {
        /// The expectation `request` establishes, or `None` for a request the
        /// delegate protocol does not cover.
        pub fn of_request(request: &DelegateRequest) -> Option<Self> {
            let kind = match request {
                DelegateRequest::GetPublicKey => ReplyKind::PublicKey,
                DelegateRequest::GetSigningKey | DelegateRequest::GetSigningKeyForPrefix { .. } => {
                    ReplyKind::SigningKey
                }
                DelegateRequest::GetKnownSites => ReplyKind::KnownSites,
                DelegateRequest::GetSiteState { .. } => ReplyKind::SiteState,
                DelegateRequest::StoreSigningKey { .. } => ReplyKind::KeyStored,
                DelegateRequest::StoreKnownSites { .. } => ReplyKind::SitesStored,
                DelegateRequest::StoreSiteState { .. } => ReplyKind::SiteStateStored,
                DelegateRequest::SignPage { .. }
                | DelegateRequest::SignPageDeletion { .. }
                | DelegateRequest::SignConfig { .. } => ReplyKind::Signed,
            };
            let prefix = match request {
                DelegateRequest::GetSiteState { prefix }
                | DelegateRequest::GetSigningKeyForPrefix { prefix } => Some(prefix.clone()),
                _ => None,
            };
            Some(Self { kind, prefix })
        }

        /// Whether `response` answers this request.
        ///
        /// A reply is accepted only when it is CONSISTENT with the request:
        ///
        /// * its shape answers the request kind;
        /// * a `SiteState` reply must echo the requested prefix — one for
        ///   another prefix is provably an answer to some other (concurrent
        ///   sweep) request, and rejecting it lets OUR reply, which is still
        ///   queued behind it, resolve the await instead;
        /// * an `Error` whose text is one of the current delegate's FROZEN
        ///   strings (the deployed WASM cannot change without the re-key this
        ///   migration exists to survive, so the strings are stable; pinned to
        ///   the delegate source by `error_classification_matches_the_shipped_delegate`)
        ///   must belong to the awaited kind — and, for the site-state absence
        ///   error, name the awaited prefix. An error a concurrent sweep probe
        ///   provoked for a different kind is thereby left to fall through.
        ///   Unrecognized error text (an older generation's wording) matches
        ///   any kind, preserving "an error proves execution" for the
        ///   executability preflight.
        pub fn matches(&self, response: &DelegateResponse) -> bool {
            match (self.kind, response) {
                (kind, DelegateResponse::Error(msg)) => {
                    error_may_answer(kind, self.prefix.as_deref(), msg)
                }
                (ReplyKind::PublicKey, DelegateResponse::PublicKey(_)) => true,
                (ReplyKind::SigningKey, DelegateResponse::SigningKey(_)) => true,
                (ReplyKind::KnownSites, DelegateResponse::KnownSites(_)) => true,
                (ReplyKind::SiteState, DelegateResponse::SiteState { prefix, .. }) => self
                    .prefix
                    .as_deref()
                    .is_none_or(|expected| expected == prefix),
                (ReplyKind::KeyStored, DelegateResponse::KeyStored) => true,
                (ReplyKind::SitesStored, DelegateResponse::SitesStored) => true,
                (ReplyKind::SiteStateStored, DelegateResponse::SiteStateStored) => true,
                (
                    ReplyKind::Signed,
                    DelegateResponse::SignedPage { .. }
                    | DelegateResponse::SignedDeletion(_)
                    | DelegateResponse::SignedConfig(_),
                ) => true,
                _ => false,
            }
        }
    }

    /// The current delegate's signing-key absence answer (`load_signing_key`).
    pub const ERR_NO_SIGNING_KEY: &str = "no signing key stored -- store key first";
    /// The same absence answer as worded by delegate V1–V5 (an em dash rather
    /// than `--`). Frozen in those deployed WASMs, so it can no longer be
    /// pinned to source; it was checked against each generation's WASM blob
    /// (present in V1–V5, absent from V6 on). Only the signing-key load path
    /// produces it, so it is narrowed exactly like [`ERR_NO_SIGNING_KEY`].
    pub const ERR_NO_SIGNING_KEY_V1_V5: &str = "no signing key stored \u{2014} store key first";
    /// The current delegate's corrupt-stored-key answer (`parse_signing_key`).
    pub const ERR_STORED_KEY_BAD_LEN: &str = "stored key is not 32 bytes";
    /// The current delegate's `StoreSigningKey` length rejection.
    pub const ERR_STORE_KEY_BAD_LEN: &str = "signing key must be 32 bytes";
    /// The current delegate's answer when the node did not store something.
    pub const ERR_NOT_STORED: &str = "the node could not store this";
    /// Prefix of the current delegate's `GetKnownSites` decode failure.
    pub const ERR_KNOWN_SITES_DECODE_PREFIX: &str = "deserialize known sites: ";
    /// Prefix of the current delegate's site-state absence answer; the rest of
    /// the string is the site prefix, which is what makes site-state absence
    /// ATTRIBUTABLE where signing-key absence is not.
    pub const ERR_NO_SITE_BACKUP_PREFIX: &str = "no backed-up state for site ";

    /// Whether `msg` is the current delegate's "no backup" answer **about
    /// `prefix`** — as opposed to about some other site's backup, or an
    /// unrelated error entirely.
    pub fn is_no_backup_error_for(msg: &str, prefix: &str) -> bool {
        msg.strip_prefix(ERR_NO_SITE_BACKUP_PREFIX) == Some(prefix)
    }

    /// Whether an in-band `Error` with text `msg` can be the answer to an
    /// outstanding request of `kind` (about `expected_prefix`, where the
    /// request named one). See [`Expectation::matches`] for the contract.
    fn error_may_answer(kind: ReplyKind, expected_prefix: Option<&str>, msg: &str) -> bool {
        if let Some(err_prefix) = msg.strip_prefix(ERR_NO_SITE_BACKUP_PREFIX) {
            return kind == ReplyKind::SiteState
                && expected_prefix.is_none_or(|expected| expected == err_prefix);
        }
        if msg == ERR_NO_SIGNING_KEY
            || msg == ERR_NO_SIGNING_KEY_V1_V5
            || msg == ERR_STORED_KEY_BAD_LEN
        {
            // The signing-key load path answers GetPublicKey, GetSigningKey
            // and GetSigningKeyForPrefix, and the Sign* requests. The V1–V5 wording is narrowed too: a
            // concurrent sweep probe's "no key" from a V3–V5 delegate would
            // otherwise resolve an awaited GetKnownSites/GetSiteState and,
            // since an unanswered export sub-request fails the fetch, turn a
            // healthy predecessor `Unresponsive` for that load.
            return matches!(
                kind,
                ReplyKind::PublicKey | ReplyKind::SigningKey | ReplyKind::Signed
            );
        }
        if msg == ERR_STORE_KEY_BAD_LEN {
            return kind == ReplyKind::KeyStored;
        }
        if msg == ERR_NOT_STORED {
            return matches!(
                kind,
                ReplyKind::KeyStored | ReplyKind::SitesStored | ReplyKind::SiteStateStored
            );
        }
        if msg.starts_with(ERR_KNOWN_SITES_DECODE_PREFIX) {
            return kind == ReplyKind::KnownSites;
        }
        // Unknown text: an older delegate generation's in-band error. Match
        // any kind — the pre-narrowing behaviour — so a legacy delegate's
        // ordinary absence answer is never turned into a 10 s timeout and a
        // false `Unresponsive` (the freenet/river#204 failure).
        true
    }

    /// The resolution state of one awaited reply.
    #[derive(Default)]
    pub struct SlotState {
        reply: Option<DelegateResponse>,
        timed_out: bool,
        aborted: bool,
        waker: Option<Waker>,
    }

    /// A handle to one awaited reply, shared between the registry (which
    /// resolves it), the timeout (which expires it), and the [`ReplyFuture`]
    /// (which awaits it).
    pub type Slot = Rc<RefCell<SlotState>>;

    /// Whether `slot` was aborted by a connection disconnect before resolving.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn is_aborted(slot: &Slot) -> bool {
        slot.borrow().aborted
    }

    /// Mark `slot` as aborted (e.g. due to a disconnect or browser/OS suspend
    /// detected via wall-clock timer drift), waking any parked awaiter after
    /// releasing the `RefCell` borrow.
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    pub fn mark_aborted(slot: &Slot) {
        let waker = {
            let mut state = slot.borrow_mut();
            if state.reply.is_some() {
                return;
            }
            state.aborted = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Expire `slot` if it has not been resolved, waking its awaiter so the
    /// round-trip resolves as `None` (silence) instead of hanging the walk.
    pub fn mark_timed_out(slot: &Slot) {
        let waker = {
            let mut state = slot.borrow_mut();
            if state.reply.is_some() || state.aborted {
                return;
            }
            state.timed_out = true;
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    struct Pending {
        target: Vec<u8>,
        expectation: Expectation,
        slot: Slot,
    }

    /// The pending-reply registry: a request parks a slot, and the response
    /// handler offers every arriving reply to it.
    pub struct PendingRegistry {
        pending: RefCell<Vec<Pending>>,
    }

    impl PendingRegistry {
        /// An empty registry.
        pub const fn new() -> Self {
            Self {
                pending: RefCell::new(Vec::new()),
            }
        }

        /// Park a slot awaiting the reply to `request` from `target`, or
        /// `None` for a request outside the delegate protocol (the caller must
        /// not send it).
        pub fn register(&self, target: &DelegateKey, request: &DelegateRequest) -> Option<Slot> {
            let expectation = Expectation::of_request(request)?;
            let slot: Slot = Rc::new(RefCell::new(SlotState::default()));
            self.pending.borrow_mut().push(Pending {
                target: target.bytes().to_vec(),
                expectation,
                slot: slot.clone(),
            });
            Some(slot)
        }

        /// Offer a delegate response to any waiting round-trip, oldest waiter
        /// first. Returns `true` if it was consumed.
        pub fn offer(&self, responding_key: &DelegateKey, response: &DelegateResponse) -> bool {
            let mut pending = self.pending.borrow_mut();
            // An await that already timed out or was aborted (e.g. by suspend
            // timer drift) has resolved as silence/error and nobody is
            // listening on it. Left parked, it would swallow the next matching
            // reply (oldest waiter first) — which may belong to a LIVE await —
            // and since an unanswered export sub-request fails the whole fetch,
            // that would turn one timeout/abort into a second, spurious one.
            pending.retain(|p| {
                let s = p.slot.borrow();
                !s.timed_out && !s.aborted
            });
            let Some(index) = pending.iter().position(|p| {
                p.target == responding_key.bytes() && p.expectation.matches(response)
            }) else {
                return false;
            };
            let entry = pending.remove(index);
            let waker = {
                let mut slot = entry.slot.borrow_mut();
                slot.reply = Some(response.clone());
                slot.waker.take()
            };
            drop(pending);
            if let Some(waker) = waker {
                waker.wake();
            }
            true
        }

        /// Abort every parked await (e.g. when the WebSocket drops mid-walk).
        ///
        /// Drains the registry and wakes every pending waiter (after releasing
        /// every `RefCell` borrow) so an interrupted migration task exits
        /// immediately instead of lingering for its 10 s per-predecessor
        /// timeouts and colliding with the reconnect's walk.
        #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
        pub fn abort_all(&self) {
            let drained: Vec<Pending> = self.pending.borrow_mut().drain(..).collect();
            let mut wakers = Vec::with_capacity(drained.len());
            for entry in drained {
                let mut slot = entry.slot.borrow_mut();
                if slot.reply.is_none() {
                    slot.aborted = true;
                    if let Some(waker) = slot.waker.take() {
                        wakers.push(waker);
                    }
                }
            }
            for waker in wakers {
                waker.wake();
            }
        }

        /// Whether any live (non-timed-out, non-aborted) await is currently
        /// parked for `target`.
        #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
        pub fn has_pending_for(&self, target: &DelegateKey) -> bool {
            let target_bytes = target.bytes();
            self.pending.borrow().iter().any(|p| {
                let s = p.slot.borrow();
                p.target == target_bytes && !s.timed_out && !s.aborted && s.reply.is_none()
            })
        }

        /// How many awaits are parked. Test observability.
        pub fn pending_len(&self) -> usize {
            self.pending.borrow().len()
        }
    }

    impl Default for PendingRegistry {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Awaits a slot's resolution: `Some(reply)`, or `None` on timeout or
    /// disconnect abort.
    pub struct ReplyFuture {
        /// The slot being awaited.
        pub slot: Slot,
    }

    impl core::future::Future for ReplyFuture {
        type Output = Option<DelegateResponse>;

        fn poll(self: core::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let mut state = self.slot.borrow_mut();
            if let Some(reply) = state.reply.take() {
                return Poll::Ready(Some(reply));
            }
            if state.timed_out || state.aborted {
                return Poll::Ready(None);
            }
            state.waker = Some(cx.waker().clone());
            Poll::Pending
        }
    }
}

// ---------------------------------------------------------------------------
// Production transport (wasm)
// ---------------------------------------------------------------------------

/// The production transport and marker store.
///
/// Delta's WebSocket transport is fire-and-forget — `send_to_delegate_key`
/// pushes a `ClientRequest` and the reply lands later in the global
/// [`super::delegate::handle_delegate_response`] — while the library's traits
/// need an awaitable round-trip. The gap is closed by the
/// [`correlation`] registry; this module contributes only the browser glue:
/// the thread-local registry instance, the send, and the reply timeout.
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
pub mod wasm_transport {
    use super::correlation::{self, PendingRegistry, Slot};
    use super::*;

    /// How long to wait for a reply before treating a predecessor as silent.
    ///
    /// A predecessor that does not answer within this bound is reported
    /// `Unresponsive` rather than silently treated as empty (the
    /// freenet/river#204 gate). Generous, because an old delegate's first
    /// execution on a cold node can be slow, and a false `Unresponsive` costs a
    /// user their signing key.
    const REPLY_TIMEOUT_MS: u32 = 10_000;

    thread_local! {
        static REGISTRY: PendingRegistry = const { PendingRegistry::new() };
        #[cfg(target_arch = "wasm32")]
        /// Page-lifetime in-memory marker fallback used when `localStorage` is
        /// unavailable (such as inside the sandboxed gateway iframe). Shared
        /// across reconnect retries within the same page load so completed
        /// predecessors are not re-walked and `InProgress { saw_data: true }`
        /// sticky-data markers survive a mid-walk disconnect.
        static IN_MEMORY_MARKERS: std::cell::RefCell<BTreeMap<Vec<u8>, MigrationMarker>> =
            const { std::cell::RefCell::new(BTreeMap::new()) };
    }

    /// Offer a delegate response to any waiting migration round-trip.
    ///
    /// Returns `true` if it was consumed by the migration. Called from
    /// [`super::super::delegate::handle_delegate_response`] BEFORE its own
    /// handling, so a reply the migration is awaiting is not also applied to UI
    /// state by the shipped sweep.
    pub fn offer_response(responding_key: &DelegateKey, response: &DelegateResponse) -> bool {
        REGISTRY.with(|registry| registry.offer(responding_key, response))
    }

    /// Park a slot for the reply to `request`, which the caller sends at once.
    pub fn expect(target: &DelegateKey, request: &DelegateRequest) -> Slot {
        let slot = REGISTRY.with(|registry| registry.register(target, request));
        let slot = slot.unwrap_or_default();
        arm_timeout(slot.clone());
        slot
    }

    /// Send `request`. All requests to a delegate go through here, or else
    /// through [`expect`]: see [`correlation`].
    pub fn send(target: &DelegateKey, request: &DelegateRequest) -> Slot {
        let slot = expect(target, request);
        let abort_slot = slot.clone();
        super::super::delegate::send_to_delegate_key_pub(request, target.clone(), move || {
            correlation::mark_aborted(&abort_slot)
        });
        slot
    }

    /// Whether any request is currently awaiting a reply from `target`.
    pub fn has_pending_for(target: &DelegateKey) -> bool {
        REGISTRY.with(|registry| registry.has_pending_for(target))
    }

    /// Transport error returned when the WebSocket disconnects mid-walk and
    /// interrupts the active secret-migration round.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct ChannelDisconnected;

    /// Abort every in-flight migration await after a WebSocket disconnect so
    /// the interrupted walk exits immediately rather than colliding with the
    /// reconnect's walk in `REGISTRY`.
    pub fn abort_pending() {
        REGISTRY.with(PendingRegistry::abort_all);
    }

    /// The production [`DeltaDelegateChannel`], bound to the secret-migration
    /// `generation` it was created for.
    pub struct WasmChannel {
        generation: u64,
    }

    impl WasmChannel {
        pub fn new(generation: u64) -> Self {
            Self { generation }
        }
    }

    impl DeltaDelegateChannel for WasmChannel {
        type Error = ChannelDisconnected;

        fn request(
            &self,
            target: &DelegateKey,
            request: DelegateRequest,
        ) -> impl Future<Output = Result<Option<DelegateResponse>, Self::Error>> {
            let generation = self.generation;
            let stale_before_send =
                !super::super::delegate::secret_migration_generation_is_current(generation);
            let slot = (!stale_before_send).then(|| send(target, &request));
            async move {
                let Some(slot) = slot else {
                    return Err(ChannelDisconnected);
                };
                let reply = correlation::ReplyFuture { slot: slot.clone() }.await;
                if correlation::is_aborted(&slot)
                    || !super::super::delegate::secret_migration_generation_is_current(generation)
                {
                    return Err(ChannelDisconnected);
                }
                Ok(reply)
            }
        }
    }

    /// Maximum acceptable wall-clock overshoot on `REPLY_TIMEOUT_MS` before
    /// treating the timeout as browser/OS suspend drift rather than genuine
    /// predecessor silence.
    const SUSPEND_DRIFT_ALLOWANCE_MS: f64 = 10_000.0;

    #[cfg(not(target_arch = "wasm32"))]
    fn arm_timeout(_: Slot) {}

    /// Fire a timer that marks the slot timed-out, so a silent predecessor
    /// resolves as `Ok(None)` (→ `Unresponsive`) instead of hanging the walk.
    ///
    /// If wall-clock elapsed time overshoots `REPLY_TIMEOUT_MS` by more than
    /// `SUSPEND_DRIFT_ALLOWANCE_MS` (e.g. laptop lid closed / tab suspended),
    /// mark the slot `aborted` instead of `timed_out` so `WasmChannel` surfaces
    /// `Err(ChannelDisconnected)` (`Unresponsive { error: Some(_) }`) and
    /// refuses to seal the walk.
    #[cfg(target_arch = "wasm32")]
    fn arm_timeout(slot: Slot) {
        let started_ms = js_sys::Date::now();
        wasm_bindgen_futures::spawn_local(async move {
            gloo_timers::future::sleep(std::time::Duration::from_millis(u64::from(
                REPLY_TIMEOUT_MS,
            )))
            .await;
            let elapsed_ms = js_sys::Date::now() - started_ms;
            if elapsed_ms > f64::from(REPLY_TIMEOUT_MS) + SUSPEND_DRIFT_ALLOWANCE_MS {
                correlation::mark_aborted(&slot);
            } else {
                correlation::mark_timed_out(&slot);
            }
        });
    }

    /// `localStorage`-backed marker store, falling back to page-lifetime
    /// thread-local memory ([`IN_MEMORY_MARKERS`]).
    ///
    /// See [`MigrationMarkerStore`] for why markers cannot live in the delegate
    /// (no generic secret-set request, and adding one would re-key it) and what
    /// the page-lifetime fallback costs in the gateway iframe.
    #[cfg(target_arch = "wasm32")]
    #[derive(Default)]
    pub struct BrowserMarkers;

    #[cfg(target_arch = "wasm32")]
    impl BrowserMarkers {
        fn storage_key(predecessor: &DelegateKey) -> String {
            format!(
                "delta_migrate_pred_{}",
                bs58::encode(predecessor.bytes()).into_string()
            )
        }
    }

    #[cfg(target_arch = "wasm32")]
    impl MigrationMarkerStore for BrowserMarkers {
        type Error = core::convert::Infallible;

        fn load(&self, predecessor: &DelegateKey) -> Result<Option<MigrationMarker>, Self::Error> {
            // Check page-lifetime in-memory markers first so a fresher marker
            // written during this page load is never shadowed by a stale
            // `localStorage` value if `set_item` failed (e.g. QuotaExceeded).
            if let Some(marker) =
                IN_MEMORY_MARKERS.with(|m| m.borrow().get(predecessor.bytes()).copied())
            {
                return Ok(Some(marker));
            }
            if let Some(value) = web_sys::window()
                .and_then(|w| w.local_storage().ok().flatten())
                .and_then(|s| s.get_item(&Self::storage_key(predecessor)).ok().flatten())
            {
                return Ok(Some(match value.as_str() {
                    "done_data" => MigrationMarker::Done { had_data: true },
                    "done_empty" => MigrationMarker::Done { had_data: false },
                    "wip_data" => MigrationMarker::InProgress { saw_data: true },
                    _ => MigrationMarker::InProgress { saw_data: false },
                }));
            }
            Ok(None)
        }

        fn store(
            &mut self,
            predecessor: &DelegateKey,
            marker: MigrationMarker,
        ) -> Result<(), Self::Error> {
            let encoded = match marker {
                MigrationMarker::Done { had_data: true } => "done_data",
                MigrationMarker::Done { had_data: false } => "done_empty",
                MigrationMarker::InProgress { saw_data: true } => "wip_data",
                MigrationMarker::InProgress { saw_data: false } => "wip_empty",
            };
            // Durable on return where storage exists; page-lifetime otherwise.
            // Both paths complete synchronously, so the marker is never batched
            // with the item writes.
            if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten())
            {
                let _ = storage.set_item(&Self::storage_key(predecessor), encoded);
            }
            IN_MEMORY_MARKERS.with(|m| {
                m.borrow_mut().insert(predecessor.bytes().to_vec(), marker);
            });
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(prefix: &str, name: &str) -> KnownSiteRecord {
        KnownSiteRecord {
            prefix: prefix.to_string(),
            name: name.to_string(),
            is_owner: true,
            contract_key_b58: None,
        }
    }

    /// The two-site case the whole read-merge-write exists for, and which no
    /// earlier Delta test covered: a site created on the OLD delegate and a
    /// DIFFERENT site created on the NEW one must BOTH survive the migration.
    ///
    /// A naive pass-through writer (`StoreKnownSites { sites: predecessor }`)
    /// would REPLACE the successor's whole list and delete site `new`. That is
    /// the mirror image of the index-skipping bug measured in another adopter:
    /// there a never-clobber pair copy HID keys, here an overwriting copy would
    /// DELETE sites.
    #[test]
    fn merge_keeps_sites_from_both_delegates() {
        let successor = vec![site("newsiteaaa", "New")];
        let predecessor = vec![site("oldsitebbb", "Old")];
        let merged = merge_known_sites(&successor, &predecessor);
        let prefixes: Vec<&str> = merged.iter().map(|r| r.prefix.as_str()).collect();
        assert_eq!(prefixes, vec!["newsiteaaa", "oldsitebbb"]);
    }

    /// Never-clobber at record granularity: the successor's own record for a
    /// prefix wins. This is what makes `UnionAllGenerations`' newest-wins
    /// guarantee hold — the library does NOT enforce it.
    #[test]
    fn successor_record_wins_over_predecessor() {
        let successor = vec![site("samesiteaa", "Renamed on new")];
        let predecessor = vec![site("samesiteaa", "Old name")];
        let merged = merge_known_sites(&successor, &predecessor);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].name, "Renamed on new");
    }

    /// A union must not resurrect a site removed in the tombstone era: the
    /// successor's tombstone outranks the predecessor's stale live record.
    #[test]
    fn successor_tombstone_blocks_predecessor_resurrection() {
        let successor = vec![KnownSiteRecord::tombstone("goneaaaaaa")];
        let predecessor = vec![site("goneaaaaaa", "Deleted site")];
        let merged = merge_known_sites(&successor, &predecessor);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].is_tombstone(), "removal must survive the merge");
    }

    /// A predecessor's tombstone for a prefix the successor never saw is carried
    /// forward as a removal, not dropped and not converted into a live site.
    #[test]
    fn predecessor_tombstone_carries_forward_as_removal() {
        let successor: Vec<KnownSiteRecord> = Vec::new();
        let predecessor = vec![KnownSiteRecord::tombstone("goneaaaaaa")];
        let merged = merge_known_sites(&successor, &predecessor);
        assert_eq!(merged.len(), 1);
        assert!(merged[0].is_tombstone());
    }

    /// The merge is idempotent, so a re-walk (which is the ORDINARY case for
    /// Delta, whose markers are page-lifetime in the production iframe) writes
    /// nothing new and the writer answers `AlreadyAuthoritative`.
    #[test]
    fn merge_is_idempotent() {
        let successor = vec![site("newsiteaaa", "New")];
        let predecessor = vec![site("oldsitebbb", "Old")];
        let once = merge_known_sites(&successor, &predecessor);
        let twice = merge_known_sites(&once, &predecessor);
        assert!(site_sets_match(&once, &twice));
    }

    /// The secret-key names this adapter writes must be exactly the ones the
    /// delegate WASM already understands. If a future edit needs a name the
    /// delegate does not have, it needs a NEW delegate request variant — which
    /// re-keys the WASM and destroys the very data this module migrates. Pin the
    /// names so that change cannot happen silently.
    #[test]
    fn delegate_migration_is_ui_side_only() {
        let delegate_src = include_str!("../../../delegates/site-delegate/src/lib.rs");
        assert!(
            delegate_src.contains(&format!("\"{SECRET_SIGNING_KEY_LEGACY}\"")),
            "legacy signing-key slot name drifted from the delegate"
        );
        assert!(
            delegate_src.contains(&format!("\"{SECRET_KNOWN_SITES}\"")),
            "known-sites slot name drifted from the delegate"
        );
        assert!(
            delegate_src.contains("delta:signing_key:{prefix}"),
            "per-prefix signing-key slot name drifted from the delegate"
        );
        assert!(
            delegate_src.contains("delta:site_state:{prefix}"),
            "site-state slot name drifted from the delegate"
        );
    }

    // -----------------------------------------------------------------------
    // The correlation boundary.
    //
    // The migration shares one reply stream, with no request ids, with the
    // shipped sweep — which sends the SAME request kinds to the SAME delegates
    // concurrently (and is FED by the migration's own replies falling through
    // to it, so the concurrency cannot be gated away). These tests drive that
    // boundary with hostile interleavings: replies that are the right kind
    // from the right delegate but answer a DIFFERENT request. The dangerous
    // property under test is that no such reply can cause a wrong write or a
    // false already-have-it skip.
    // -----------------------------------------------------------------------

    use super::super::delegate_migration_differential as diff;
    use super::correlation;

    /// Wraps the differential [`diff::FakeNode`], substituting a forged reply
    /// for requests the interceptor claims — the host-side stand-in for a
    /// mis-correlated reply picked out of the shared reply stream.
    struct HostileChannel<'a, F>
    where
        F: Fn(&DelegateKey, &DelegateRequest) -> Option<DelegateResponse>,
    {
        inner: &'a diff::FakeNode,
        intercept: F,
    }

    impl<F> DeltaDelegateChannel for HostileChannel<'_, F>
    where
        F: Fn(&DelegateKey, &DelegateRequest) -> Option<DelegateResponse>,
    {
        type Error = core::convert::Infallible;

        async fn request(
            &self,
            target: &DelegateKey,
            request: DelegateRequest,
        ) -> Result<Option<DelegateResponse>, Self::Error> {
            if let Some(forged) = (self.intercept)(target, &request) {
                return Ok(Some(forged));
            }
            self.inner.request(target, request).await
        }
    }

    // --- registry: which replies may resolve an await at all ---

    /// The error classifier narrows `Error` matching by recognizing the
    /// CURRENT delegate's error strings. That is sound only because the
    /// deployed delegate WASM cannot change without the re-key this migration
    /// exists to survive — so pin every classified string to the delegate
    /// source, exactly as `delegate_migration_is_ui_side_only` pins the slot
    /// names. If this fails, the classifier and the delegate have drifted and
    /// the narrowing is misclassifying real answers.
    #[test]
    fn error_classification_matches_the_shipped_delegate() {
        let delegate_src = include_str!("../../../delegates/site-delegate/src/lib.rs");
        for (needle, what) in [
            (
                format!("\"{}\"", correlation::ERR_NO_SIGNING_KEY),
                "signing-key absence",
            ),
            (
                format!("\"{}\"", correlation::ERR_STORED_KEY_BAD_LEN),
                "corrupt stored key",
            ),
            (
                format!("\"{}\"", correlation::ERR_STORE_KEY_BAD_LEN),
                "store-key length rejection",
            ),
            (
                format!("\"{}\"", correlation::ERR_NOT_STORED),
                "failed store",
            ),
            (
                format!("\"{}{{e}}\"", correlation::ERR_KNOWN_SITES_DECODE_PREFIX),
                "known-sites decode failure",
            ),
            (
                format!("\"{}{{prefix}}\"", correlation::ERR_NO_SITE_BACKUP_PREFIX),
                "site-state absence",
            ),
        ] {
            assert!(
                delegate_src.contains(&needle),
                "{what} error string drifted from the delegate: {needle} not found"
            );
        }
    }

    /// Defect 4: `Error` used to match ANY pending kind, so an error provoked
    /// by a concurrent sweep probe (post-re-key, the current delegate answers
    /// "no signing key stored" to every per-prefix probe — these are COMMON,
    /// not rare) could resolve the migration's await for a totally different
    /// kind, e.g. its known-sites read.
    #[test]
    fn a_signing_key_error_does_not_resolve_a_known_sites_await() {
        let registry = correlation::PendingRegistry::new();
        let target = diff::delegate_key([0x11; 32]);
        let slot = registry
            .register(&target, &DelegateRequest::GetKnownSites)
            .expect("GetKnownSites is a protocol request");

        let sweep_error =
            DelegateResponse::Error("no signing key stored -- store key first".into());
        assert!(
            !registry.offer(&target, &sweep_error),
            "a signing-key absence error must not resolve a KnownSites await"
        );
        assert_eq!(registry.pending_len(), 1, "the await must still be parked");

        // The genuine reply, arriving later, still resolves it.
        let genuine = DelegateResponse::KnownSites(Vec::new());
        assert!(registry.offer(&target, &genuine));
        let got = diff::block_on(correlation::ReplyFuture { slot });
        assert!(matches!(got, Some(DelegateResponse::KnownSites(_))));
    }

    #[test]
    fn a_failed_store_answers_only_a_store() {
        let target = diff::delegate_key([0x12; 32]);
        let failed = DelegateResponse::Error(correlation::ERR_NOT_STORED.into());
        let answers = |request| {
            let registry = correlation::PendingRegistry::new();
            registry.register(&target, &request).unwrap();
            registry.offer(&target, &failed)
        };
        assert!(answers(DelegateRequest::StoreKnownSites { sites: vec![] }));
        assert!(!answers(DelegateRequest::GetKnownSites));
        assert!(!answers(DelegateRequest::GetSigningKey));
    }

    /// Defect 2, transport half: a `SiteState` reply echoes its prefix, so a
    /// reply for another site's backup is detectably not ours and must fall
    /// through to the sweep (which is its real addressee) instead of resolving
    /// our await.
    #[test]
    fn a_site_state_reply_for_the_wrong_prefix_is_rejected() {
        let registry = correlation::PendingRegistry::new();
        let target = diff::delegate_key([0x22; 32]);
        let p1 = diff::prefix_of_seed(1);
        let p2 = diff::prefix_of_seed(2);
        let slot = registry
            .register(
                &target,
                &DelegateRequest::GetSiteState { prefix: p1.clone() },
            )
            .expect("GetSiteState is a protocol request");

        let other_sites_backup = DelegateResponse::SiteState {
            prefix: p2,
            state_bytes: vec![1, 2, 3],
        };
        assert!(
            !registry.offer(&target, &other_sites_backup),
            "a SiteState reply for another prefix must not resolve this await"
        );
        assert_eq!(registry.pending_len(), 1);

        let ours = DelegateResponse::SiteState {
            prefix: p1,
            state_bytes: vec![9],
        };
        assert!(registry.offer(&target, &ours));
        assert!(diff::block_on(correlation::ReplyFuture { slot }).is_some());
    }

    /// The delegate's site-state absence error carries the prefix in its text
    /// ("no backed-up state for site {prefix}", frozen in the deployed WASM),
    /// so absence is attributable: an absence error about ANOTHER prefix must
    /// not stand in for an answer about ours.
    #[test]
    fn a_site_state_absence_error_is_scoped_to_its_prefix() {
        let registry = correlation::PendingRegistry::new();
        let target = diff::delegate_key([0x33; 32]);
        let p1 = diff::prefix_of_seed(1);
        let p2 = diff::prefix_of_seed(2);
        let slot = registry
            .register(
                &target,
                &DelegateRequest::GetSiteState { prefix: p1.clone() },
            )
            .expect("GetSiteState is a protocol request");

        let other = DelegateResponse::Error(format!("no backed-up state for site {p2}"));
        assert!(
            !registry.offer(&target, &other),
            "an absence error about another prefix must not resolve this await"
        );

        let ours = DelegateResponse::Error(format!("no backed-up state for site {p1}"));
        assert!(
            registry.offer(&target, &ours),
            "the absence error about OUR prefix is the genuine answer"
        );
        assert!(matches!(
            diff::block_on(correlation::ReplyFuture { slot }),
            Some(DelegateResponse::Error(_))
        ));
    }

    /// Compat pin: an error string this module does not recognize (an older
    /// delegate generation's wording) must still match any kind — otherwise a
    /// legacy delegate's ordinary absence answer becomes a 10 s timeout and a
    /// false `Unresponsive`, the freenet/river#204 failure.
    #[test]
    fn an_unrecognized_error_string_still_resolves_a_probe() {
        let registry = correlation::PendingRegistry::new();
        let target = diff::delegate_key([0x44; 32]);
        let slot = registry
            .register(&target, &DelegateRequest::GetPublicKey)
            .expect("GetPublicKey is a protocol request");
        let vintage = DelegateResponse::Error("no key".into());
        assert!(
            registry.offer(&target, &vintage),
            "an unknown error string must conservatively answer any await"
        );
        assert!(diff::block_on(correlation::ReplyFuture { slot }).is_some());
    }

    /// Compat pin: the current delegate's signing-key absence error must keep
    /// answering a signing-key await — it is the ordinary "not stored" answer
    /// `has_signing_key` depends on. Narrowing `Error` matching must never
    /// narrow this away.
    #[test]
    fn the_signing_key_absence_error_still_answers_a_signing_key_await() {
        let registry = correlation::PendingRegistry::new();
        let target = diff::delegate_key([0x55; 32]);
        let slot = registry
            .register(
                &target,
                &DelegateRequest::GetSigningKeyForPrefix {
                    prefix: diff::prefix_of_seed(1),
                },
            )
            .expect("GetSigningKeyForPrefix is a protocol request");
        let absence = DelegateResponse::Error("no signing key stored -- store key first".into());
        assert!(registry.offer(&target, &absence));
        assert!(diff::block_on(correlation::ReplyFuture { slot }).is_some());
    }

    /// A reply from a different delegate never resolves an await, whatever its
    /// kind. (Held by the shipped code too; pinned now that it is host-testable.)
    #[test]
    fn a_reply_from_a_different_delegate_is_never_consumed() {
        let registry = correlation::PendingRegistry::new();
        let awaited = diff::delegate_key([0x66; 32]);
        let other = diff::delegate_key([0x77; 32]);
        let _slot = registry
            .register(&awaited, &DelegateRequest::GetKnownSites)
            .expect("GetKnownSites is a protocol request");
        assert!(!registry.offer(&other, &DelegateResponse::KnownSites(Vec::new())));
        assert_eq!(registry.pending_len(), 1);
    }

    // --- adapter: decisions must be safe under mis-correlation ---

    /// V8 to V12. `LIVE_RECORDS_FROM` is V11.
    #[test]
    fn the_site_list_comes_from_v11_if_the_node_never_had_v12() {
        let holding = |tags: &[u8]| {
            let mut delegate = diff::DelegateFixture::modern();
            let records = tags
                .iter()
                .map(|t| diff::site(&diff::prefix_of_seed(*t), "s"));
            delegate.known_sites = records.collect();
            delegate
        };
        let mut v12 = holding(&[4]);
        v12.reachable = false;
        let (v10, v11) = (holding(&[1]), holding(&[2, 3]));
        let mut fixture = diff::Fixture {
            predecessors: vec![holding(&[]), holding(&[]), v10, v11, v12],
            successor: diff::DelegateFixture::modern(),
        };
        let last = fixture.lineage()[4].generation;
        assert_eq!(last, LIVE_RECORDS_FROM + 1, "fixture: the last is V12");
        let sites = |tags: &[u8]| tags.iter().map(|t| diff::prefix_of_seed(*t)).collect();
        let (landed, _) = diff::run_adoption(&fixture);
        assert_eq!(landed.live_sites, sites(&[2, 3]));

        // With V12 there, both count, and a removal under V12 stands.
        fixture.predecessors[4].reachable = true;
        let removed = KnownSiteRecord::tombstone(diff::prefix_of_seed(3));
        fixture.predecessors[4].known_sites.push(removed);
        let (landed, _) = diff::run_adoption(&fixture);
        assert_eq!(landed.live_sites, sites(&[2, 4]));
        assert_eq!(landed.tombstoned_sites, sites(&[3]));
    }

    /// The last-write gate in `import_signing_key`, pinned directly: bytes
    /// that do not derive the supplied prefix are refused BEFORE any delegate
    /// round-trip, permanently (the keypair IS the site identity, so the
    /// verdict is stable across versions — never retryable). Every current
    /// caller derives the prefix from the bytes first, so this gate is
    /// defence in depth against a future caller trusting a request-side label
    /// again — and an unpinned defence-in-depth guard is worth nothing,
    /// because the change it exists to catch would delete or bypass it
    /// silently. Deleting the gate makes this test fail.
    #[test]
    fn a_key_is_never_written_under_a_prefix_it_does_not_derive() {
        use freenet_migrate::RetryAdvice;

        let fixture = diff::Fixture {
            predecessors: Vec::new(),
            successor: diff::DelegateFixture::modern(),
        };
        let node = diff::FakeNode::new(&fixture);
        let mut markers = diff::MemoryMarkers::default();
        let mut io = DeltaSuccessorIo::new(
            &node,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            None,
        );

        // Bytes that derive prefix_of_seed(2), offered under p1's slot.
        let p1 = diff::prefix_of_seed(1);
        let foreign = diff::signing_key_seed(2).to_vec();
        let result = diff::block_on(io.import_signing_key(p1.clone(), foreign));
        assert!(
            matches!(
                &result,
                ItemWrite::Failed {
                    error: WriteError::Malformed("signing key"),
                    retry: RetryAdvice::Permanent,
                }
            ),
            "a foreign key under p1 must be refused permanently, got {result:?}"
        );
        assert!(
            node.log.borrow().is_empty(),
            "the gate must refuse before ANY delegate round-trip — it may not \
             depend on what the (possibly mis-correlated) channel answers"
        );
        assert!(
            node.successor_state().per_prefix_keys.is_empty(),
            "nothing may be written to the slot"
        );

        // Control: the gate must not over-block — the same bytes under the
        // prefix they DO derive import normally.
        let own = diff::prefix_of_seed(2);
        let result =
            diff::block_on(io.import_signing_key(own.clone(), diff::signing_key_seed(2).to_vec()));
        assert!(matches!(result, ItemWrite::Written), "got {result:?}");
        assert_eq!(
            node.successor_state().per_prefix_keys.get(&own),
            Some(&diff::signing_key_seed(2)),
        );
    }

    /// Defect 3, the successor half — the data-loss headline. While the
    /// migration imports p1's key, its "does the successor already hold p1's
    /// key?" probe is answered by a reply carrying ANOTHER site's key (a
    /// concurrent sweep probe's reply; `SigningKey` carries no prefix, so the
    /// registry cannot tell). Treating that as "already have it" reports
    /// `AlreadyAuthoritative` while p1's key is never imported — silent,
    /// permanent key loss once a durable Done marker seals it.
    #[test]
    fn a_mis_correlated_signing_key_reply_cannot_fake_already_authoritative() {
        let p1 = diff::prefix_of_seed(1);
        let mut predecessor = diff::DelegateFixture::modern();
        predecessor.known_sites = vec![diff::site(&p1, "Mine")];
        predecessor
            .per_prefix_keys
            .insert(p1.clone(), diff::signing_key_seed(1));
        let fixture = diff::Fixture {
            predecessors: vec![predecessor],
            successor: diff::DelegateFixture::modern(),
        };
        let node = diff::FakeNode::new(&fixture);

        let successor_bytes = diff::successor_key_bytes();
        let p1_for_intercept = p1.clone();
        let channel = HostileChannel {
            inner: &node,
            intercept: move |target: &DelegateKey, request: &DelegateRequest| match request {
                DelegateRequest::GetSigningKeyForPrefix { prefix }
                    if target.bytes() == successor_bytes.as_slice()
                        && *prefix == p1_for_intercept =>
                {
                    // p2's key, as a sweep probe for p2 would elicit.
                    Some(DelegateResponse::SigningKey(
                        diff::signing_key_seed(2).to_vec(),
                    ))
                }
                _ => None,
            },
        };

        let mut markers = diff::MemoryMarkers::default();
        let report = diff::block_on(run_delegate_migration(
            &channel,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            &fixture.lineage(),
            Vec::new(),
        ));

        let landed = node.successor_state();
        assert_eq!(
            landed.per_prefix_keys.get(&p1),
            Some(&diff::signing_key_seed(1)),
            "p1's key must be imported: another site's key satisfying the \
             has-key probe is a mis-correlation, not evidence the successor \
             holds p1's key"
        );
        assert!(
            report.is_complete(),
            "the import went through, so the report should be clean"
        );
    }

    /// Defect 3, the predecessor half. The reply to the migration's per-prefix
    /// probe of p1 carries a DIFFERENT site's key. This is not only the
    /// concurrent case: the real delegate's `load_signing_key` FALLS BACK to
    /// the legacy single slot, so `GetSigningKeyForPrefix { p1 }` legitimately
    /// returns another site's key even sequentially. Attributing those bytes
    /// to p1 writes the wrong key under `delta:signing_key:p1`, sealed in by
    /// never-clobber — the site becomes permanently unusable while the report
    /// reads `Imported`.
    #[test]
    fn a_fallback_signing_key_reply_is_never_written_under_the_probed_prefix() {
        let p1 = diff::prefix_of_seed(1);
        let q = diff::prefix_of_seed(9);
        let mut predecessor = diff::DelegateFixture::modern();
        // p1 is listed but its per-prefix key is stored nowhere; the legacy
        // single slot holds site q's key, which the fallback serves.
        predecessor.known_sites = vec![diff::site(&p1, "Keyless")];
        predecessor.legacy_key = Some(diff::signing_key_seed(9));
        let fixture = diff::Fixture {
            predecessors: vec![predecessor],
            successor: diff::DelegateFixture::modern(),
        };
        let node = diff::FakeNode::new(&fixture);

        let mut markers = diff::MemoryMarkers::default();
        let _report = diff::block_on(run_delegate_migration(
            &node,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            &fixture.lineage(),
            Vec::new(),
        ));

        let landed = node.successor_state();
        assert_ne!(
            landed.per_prefix_keys.get(&p1),
            Some(&diff::signing_key_seed(9)),
            "q's key must never be written under p1's slot — that is the \
             permanent wrong-key corruption"
        );
        assert_eq!(
            landed.per_prefix_keys.get(&q),
            Some(&diff::signing_key_seed(9)),
            "the recovered key must land under the prefix it actually derives"
        );
    }

    /// The same gate reached the way it will actually be reached in the field,
    /// rather than by a direct call (see
    /// `a_key_is_never_written_under_a_prefix_it_does_not_derive` for the unit
    /// half): a predecessor whose `delta:signing_key:{p1}` slot ALREADY holds a
    /// different site's key.
    ///
    /// That is not hypothetical — it is precisely the wreckage a pre-fix build
    /// could have written, since the old probe path attributed a
    /// legacy-fallback reply to the probed prefix. So the first thing this
    /// migration must not do is faithfully copy that corruption forward, where
    /// never-clobber would then refuse to correct it forever.
    ///
    /// Mutation evidence, and the reason this test is worth keeping alongside
    /// the unit one: TWO independent layers stop this, and each covers for the
    /// other, so no single mutation trips this test. Breaking the enumeration
    /// re-homing alone routes the pair to `import_signing_key`, where the
    /// last-write gate refuses it; deleting the gate alone leaves the
    /// re-homing to place the key correctly. Only removing BOTH lands q's key
    /// under p1, and then this test fails. It therefore pins the *property*
    /// rather than either mechanism — which is exactly what should survive a
    /// future refactor that legitimately replaces one of the two layers.
    #[test]
    fn a_mis_slotted_predecessor_key_is_not_copied_forward() {
        let p1 = diff::prefix_of_seed(1);
        let q = diff::prefix_of_seed(9);
        let mut predecessor = diff::DelegateFixture::modern();
        // Mis-slotted: p1's slot holds q's key.
        predecessor
            .per_prefix_keys
            .insert(p1.clone(), diff::signing_key_seed(9));
        predecessor.known_sites = vec![diff::site(&p1, "Mis-slotted")];
        let fixture = diff::Fixture {
            predecessors: vec![predecessor],
            successor: diff::DelegateFixture::modern(),
        };
        let node = diff::FakeNode::new(&fixture);

        let mut markers = diff::MemoryMarkers::default();
        let _report = diff::block_on(run_delegate_migration(
            &node,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            &fixture.lineage(),
            Vec::new(),
        ));

        let landed = node.successor_state();
        assert_ne!(
            landed.per_prefix_keys.get(&p1),
            Some(&diff::signing_key_seed(9)),
            "a key that does not derive p1 must never be written under p1, \
             however it reached the writer — copying a predecessor's existing \
             mis-slotting forward makes the corruption permanent, because \
             never-clobber then refuses to correct it"
        );
        // Whatever the writer decides to do with such an item, the one thing it
        // may not do is honour the slot it was labelled with.
        if let Some(landed_under_q) = landed.per_prefix_keys.get(&q) {
            assert_eq!(
                landed_under_q,
                &diff::signing_key_seed(9),
                "if the key is re-homed at all, it goes to the prefix it derives"
            );
        }
    }

    /// The next delegate upgrade must carry the keys of second-format sites,
    /// each to its own slot. The same bytes would also fit a first-format site.
    #[test]
    fn the_key_of_a_second_format_site_keeps_its_slot() {
        let secret = diff::signing_key_seed(1);
        let new = super::super::second_format::site_of_secret(&secret).unwrap();
        let new = new.to_string();
        let mut predecessor = diff::DelegateFixture::modern();
        predecessor.per_prefix_keys.insert(new.clone(), secret);
        predecessor.known_sites = vec![diff::site(&new, "New")];
        let fixture = diff::Fixture {
            predecessors: vec![predecessor],
            successor: diff::DelegateFixture::modern(),
        };
        let node = diff::FakeNode::new(&fixture);
        diff::block_on(run_delegate_migration(
            &node,
            &mut diff::MemoryMarkers::default(),
            diff::delegate_key(diff::successor_key_bytes()),
            &fixture.lineage(),
            Vec::new(),
        ));
        let landed = node.successor_state().per_prefix_keys;
        assert_eq!(landed, [(new, secret)].into());
    }

    /// Defect 1's residual (the lead analysis called `GetKnownSites`
    /// cross-matching harmless; this is the one case it is not): the
    /// read-merge-write's READ can be satisfied by a mis-correlated reply
    /// snapshotted BEFORE the migration's own previous merge was stored. The
    /// merge then rebuilds from the stale base and the follow-up
    /// `StoreKnownSites` — a whole-list REPLACE — rolls the earlier
    /// generation's contribution back off the delegate.
    ///
    /// The second write here is an OLDER generation's tombstone contribution
    /// (the only known-sites content the generation gate accepts from older
    /// generations), landing after the newest generation's site was merged; a
    /// stale-empty base for it must not unwind that site.
    #[test]
    fn a_stale_known_sites_read_cannot_roll_back_an_earlier_generations_merge() {
        let a = diff::prefix_of_seed(1);
        let gone = diff::prefix_of_seed(3);
        let mut older = diff::DelegateFixture::modern();
        older.known_sites = vec![delta_core::KnownSiteRecord::tombstone(&gone)];
        let mut newer = diff::DelegateFixture::modern();
        newer.known_sites = vec![diff::site(&a, "On the newer delegate")];
        let fixture = diff::Fixture {
            predecessors: vec![older, newer],
            successor: diff::DelegateFixture::modern(),
        };
        let node = diff::FakeNode::new(&fixture);

        // EVERY read of the successor's list is answered stale-empty — the
        // worst case for a mis-correlated snapshot.
        let successor_bytes = diff::successor_key_bytes();
        let channel = HostileChannel {
            inner: &node,
            intercept: move |target: &DelegateKey, request: &DelegateRequest| match request {
                DelegateRequest::GetKnownSites if target.bytes() == successor_bytes.as_slice() => {
                    Some(DelegateResponse::KnownSites(Vec::new()))
                }
                _ => None,
            },
        };

        let mut markers = diff::MemoryMarkers::default();
        let _report = diff::block_on(run_delegate_migration(
            &channel,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            &fixture.lineage(),
            Vec::new(),
        ));

        let landed = node.successor_state();
        let live: Vec<&str> = landed
            .known_sites
            .iter()
            .filter(|r| !r.is_tombstone())
            .map(|r| r.prefix.as_str())
            .collect();
        assert!(
            live.contains(&a.as_str()),
            "the newest generation's site must survive the older generation's \
             tombstone merge even when that merge's read base is stale; got {live:?}"
        );
        assert!(
            landed
                .known_sites
                .iter()
                .any(|r| r.is_tombstone() && r.prefix == gone),
            "and the older generation's tombstone must still be carried forward"
        );
    }

    /// Defect 2, the adapter half. The successor-side "do we already hold a
    /// backup for p1?" probe is answered by a NON-EMPTY `SiteState` reply for
    /// p2. Reading it as "yes" skips importing p1's backup with a clean
    /// report — if the network copy is gone, that backup was the user's only
    /// copy. The reply must instead be rejected as not-our-answer, leaving the
    /// item retryable (report NOT complete), never silently skipped.
    #[test]
    fn a_wrong_prefix_site_state_reply_does_not_pass_the_exists_check() {
        let p1 = diff::prefix_of_seed(1);
        let p2 = diff::prefix_of_seed(2);
        let mut predecessor = diff::DelegateFixture::modern();
        predecessor.known_sites = vec![diff::site(&p1, "Backed up")];
        predecessor.site_states.insert(p1.clone(), vec![0xAB; 16]);
        let fixture = diff::Fixture {
            predecessors: vec![predecessor],
            successor: diff::DelegateFixture::modern(),
        };
        let node = diff::FakeNode::new(&fixture);

        let successor_bytes = diff::successor_key_bytes();
        let p1_for_intercept = p1.clone();
        let channel = HostileChannel {
            inner: &node,
            intercept: move |target: &DelegateKey, request: &DelegateRequest| match request {
                DelegateRequest::GetSiteState { prefix }
                    if target.bytes() == successor_bytes.as_slice()
                        && *prefix == p1_for_intercept =>
                {
                    Some(DelegateResponse::SiteState {
                        prefix: p2.clone(),
                        state_bytes: vec![0xCD; 8],
                    })
                }
                _ => None,
            },
        };

        let mut markers = diff::MemoryMarkers::default();
        let report = diff::block_on(run_delegate_migration(
            &channel,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            &fixture.lineage(),
            Vec::new(),
        ));

        assert!(
            !report.is_complete(),
            "a mis-correlated exists-check answer must leave the backup item \
             retryable, never silently skipped with a clean report"
        );
        assert!(
            node.successor_state().site_states.is_empty(),
            "and nothing may be written from an unverified answer"
        );
    }

    // --- freenet/delta#100: a partial export must never be sealed ---

    /// Wraps the differential [`diff::FakeNode`], turning chosen requests into
    /// silence (`Ok(None)`), as a lost request or a 10 s timeout would.
    struct SilencingChannel<'a, F>
    where
        F: Fn(&DelegateKey, &DelegateRequest) -> bool,
    {
        inner: &'a diff::FakeNode,
        silence: F,
    }

    impl<F> DeltaDelegateChannel for SilencingChannel<'_, F>
    where
        F: Fn(&DelegateKey, &DelegateRequest) -> bool,
    {
        type Error = core::convert::Infallible;

        async fn request(
            &self,
            target: &DelegateKey,
            request: DelegateRequest,
        ) -> Result<Option<DelegateResponse>, Self::Error> {
            if (self.silence)(target, &request) {
                return Ok(None);
            }
            self.inner.request(target, request).await
        }
    }

    fn request_name(request: &DelegateRequest) -> &'static str {
        match request {
            DelegateRequest::GetKnownSites => "GetKnownSites",
            DelegateRequest::GetSigningKey => "GetSigningKey",
            DelegateRequest::GetSigningKeyForPrefix { .. } => "GetSigningKeyForPrefix",
            DelegateRequest::GetSiteState { .. } => "GetSiteState",
            _ => "other",
        }
    }

    /// A modern predecessor holding one of everything `fetch_secrets` reads:
    /// a listed site `p1` with a per-prefix key and a state backup, plus a
    /// legacy single-slot key belonging to site `p2`.
    fn full_predecessor_fixture() -> (diff::Fixture, String, String) {
        let p1 = diff::prefix_of_seed(1);
        let p2 = diff::prefix_of_seed(2);
        let mut predecessor = diff::DelegateFixture::modern();
        predecessor.known_sites = vec![diff::site(&p1, "Listed")];
        predecessor
            .per_prefix_keys
            .insert(p1.clone(), diff::signing_key_seed(1));
        predecessor.legacy_key = Some(diff::signing_key_seed(2));
        predecessor.site_states.insert(p1.clone(), vec![0xAB; 16]);
        let fixture = diff::Fixture {
            predecessors: vec![predecessor],
            successor: diff::DelegateFixture::modern(),
        };
        (fixture, p1, p2)
    }

    fn assert_everything_landed(node: &diff::FakeNode, p1: &str, p2: &str, what: &str) {
        let landed = node.successor_state();
        assert_eq!(
            landed.per_prefix_keys.get(p1),
            Some(&diff::signing_key_seed(1)),
            "{what}: p1's per-prefix key must land"
        );
        assert_eq!(
            landed.per_prefix_keys.get(p2),
            Some(&diff::signing_key_seed(2)),
            "{what}: the legacy-slot key must land under p2"
        );
        assert!(
            landed.site_states.contains_key(p1),
            "{what}: p1's state backup must land"
        );
        assert!(
            landed.known_sites.iter().any(|r| r.prefix == p1),
            "{what}: p1 must be in the successor's site list"
        );
    }

    /// The freenet/delta#100 headline. Any export sub-request that goes
    /// unanswered AFTER the executability probe succeeded made `fetch_secrets`
    /// return a smaller `Ok`; the library imported it, sealed the predecessor
    /// `Done`, and never asked for the missing secrets again. Each sub-request
    /// is silenced in turn: the run must report the predecessor
    /// `Unresponsive`, leave it unsealed, and a later healthy run (with the
    /// SAME, durable markers) must recover everything.
    #[test]
    fn a_silent_export_sub_request_is_retried_never_sealed() {
        for silenced in [
            "GetKnownSites",
            "GetSigningKey",
            "GetSigningKeyForPrefix",
            "GetSiteState",
        ] {
            let (fixture, p1, p2) = full_predecessor_fixture();
            let node = diff::FakeNode::new(&fixture);
            let predecessor = diff::delegate_key(diff::gen_hash(0));
            let predecessor_bytes = predecessor.bytes().to_vec();
            let lineage = fixture.lineage();
            let mut markers = diff::MemoryMarkers::default();

            let channel = SilencingChannel {
                inner: &node,
                silence: |target: &DelegateKey, request: &DelegateRequest| {
                    target.bytes() == predecessor_bytes.as_slice()
                        && request_name(request) == silenced
                },
            };
            let first = diff::block_on(run_delegate_migration(
                &channel,
                &mut markers,
                diff::delegate_key(diff::successor_key_bytes()),
                &lineage,
                Vec::new(),
            ));
            assert!(
                first.any_unresponsive(),
                "silenced {silenced}: an export missing a sub-request's answer must be \
                 reported Unresponsive, not imported as if complete"
            );
            assert!(
                !matches!(
                    markers.load(&predecessor).unwrap(),
                    Some(MigrationMarker::Done { .. })
                ),
                "silenced {silenced}: a partial export must never earn a Done marker"
            );

            // The next load, the predecessor answers everything.
            let second = diff::block_on(run_delegate_migration(
                &node,
                &mut markers,
                diff::delegate_key(diff::successor_key_bytes()),
                &lineage,
                Vec::new(),
            ));
            assert!(
                second.is_complete(),
                "silenced {silenced}: the retry should complete"
            );
            assert_everything_landed(&node, &p1, &p2, &format!("silenced {silenced}"));
        }
    }

    /// The issue's second case: a reply that does not answer the request.
    /// Neither a reply of the wrong kind nor an unrecognised in-band error is
    /// an answer about the data, so both must fail the fetch.
    #[test]
    fn a_reply_that_does_not_answer_an_export_sub_request_is_retried() {
        for (forged_for, forged) in [
            ("GetKnownSites", DelegateResponse::KeyStored),
            ("GetSigningKey", DelegateResponse::SitesStored),
            (
                "GetSiteState",
                DelegateResponse::Error("something went wrong".into()),
            ),
            (
                "GetSigningKeyForPrefix",
                DelegateResponse::Error("something went wrong".into()),
            ),
            (
                "GetKnownSites",
                DelegateResponse::Error("something went wrong".into()),
            ),
            (
                "GetSigningKey",
                DelegateResponse::Error("something went wrong".into()),
            ),
            ("GetSigningKeyForPrefix", DelegateResponse::SitesStored),
            ("GetSiteState", DelegateResponse::KeyStored),
            // Absence of ANOTHER site's backup says nothing about p1's.
            (
                "GetSiteState",
                DelegateResponse::Error(format!(
                    "{}someothersite",
                    correlation::ERR_NO_SITE_BACKUP_PREFIX
                )),
            ),
        ] {
            let (fixture, _, _) = full_predecessor_fixture();
            let node = diff::FakeNode::new(&fixture);
            let predecessor = diff::delegate_key(diff::gen_hash(0));
            let predecessor_bytes = predecessor.bytes().to_vec();
            let mut markers = diff::MemoryMarkers::default();
            let channel = HostileChannel {
                inner: &node,
                intercept: |target: &DelegateKey, request: &DelegateRequest| {
                    (target.bytes() == predecessor_bytes.as_slice()
                        && request_name(request) == forged_for)
                        .then(|| forged.clone())
                },
            };
            let report = diff::block_on(run_delegate_migration(
                &channel,
                &mut markers,
                diff::delegate_key(diff::successor_key_bytes()),
                &fixture.lineage(),
                Vec::new(),
            ));
            assert!(
                report.any_unresponsive(),
                "{forged_for} answered with {forged:?}: must be reported Unresponsive"
            );
            assert!(
                !matches!(
                    markers.load(&predecessor).unwrap(),
                    Some(MigrationMarker::Done { .. })
                ),
                "{forged_for} answered with {forged:?}: must not be sealed"
            );
        }
    }

    /// The other side of the line: the delegate's DEFINITE answers that mean
    /// "nothing usable here" must not be mistaken for failures, or a healthy
    /// predecessor is re-walked forever and its other secrets never import.
    /// Covers the V1–V5 em-dash wording of the signing-key absence, a corrupt
    /// stored key, and the known-sites decode error (a permanently corrupt list must not withhold
    /// the predecessor's signing keys).
    #[test]
    fn a_definite_nothing_usable_answer_is_not_a_failure() {
        let p1 = diff::prefix_of_seed(1);
        let mut predecessor = diff::DelegateFixture::modern();
        predecessor
            .per_prefix_keys
            .insert(p1.clone(), diff::signing_key_seed(1));
        let fixture = diff::Fixture {
            predecessors: vec![predecessor],
            successor: diff::DelegateFixture::modern(),
        };
        let node = diff::FakeNode::new(&fixture);
        let predecessor_bytes = diff::gen_hash(0).to_vec();
        let p1_probe = p1.clone();
        let channel = HostileChannel {
            inner: &node,
            intercept: |target: &DelegateKey, request: &DelegateRequest| {
                if target.bytes() != predecessor_bytes.as_slice() {
                    return None;
                }
                match request {
                    DelegateRequest::GetKnownSites => Some(DelegateResponse::Error(format!(
                        "{}unexpected end of input",
                        correlation::ERR_KNOWN_SITES_DECODE_PREFIX
                    ))),
                    DelegateRequest::GetSigningKey => Some(DelegateResponse::Error(
                        correlation::ERR_NO_SIGNING_KEY_V1_V5.into(),
                    )),
                    // A corrupt stored key: an answer, nothing to import.
                    DelegateRequest::GetSigningKeyForPrefix { prefix } if *prefix != p1_probe => {
                        Some(DelegateResponse::Error(
                            correlation::ERR_STORED_KEY_BAD_LEN.into(),
                        ))
                    }
                    _ => None,
                }
            },
        };
        let mut markers = diff::MemoryMarkers::default();
        let report = diff::block_on(run_delegate_migration(
            &channel,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            &fixture.lineage(),
            // p1 is known locally, so it is probed despite the corrupt list;
            // so is a second site whose stored key is corrupt.
            vec![p1.clone(), diff::prefix_of_seed(4)],
        ));
        assert!(
            !report.any_unresponsive() && report.is_complete(),
            "recognised 'nothing usable' answers are answers, not failures"
        );
        assert_eq!(
            node.successor_state().per_prefix_keys.get(&p1),
            Some(&diff::signing_key_seed(1)),
            "the per-prefix key must still import"
        );
    }

    /// The flip side of treating silence as failure: an old generation must
    /// never be SENT a request its WASM cannot deserialize, because that
    /// silence is permanent and would make it `Unresponsive` on every load,
    /// withholding the data it CAN give. Covers every capability band:
    /// V1 (only `GetPublicKey`), V3 (adds `GetKnownSites`), V4 (adds
    /// `GetSigningKey`), V5 (adds `GetSiteState`), and a modern generation.
    #[test]
    fn old_generations_are_only_sent_requests_they_understand() {
        // V1 holds a key in its single slot, but has no request to export it.
        let v1 = diff::DelegateFixture {
            reachable: true,
            legacy_key: Some(diff::signing_key_seed(1)),
            ..Default::default()
        };
        let p3 = diff::prefix_of_seed(3);
        let v3 = diff::DelegateFixture {
            reachable: true,
            generation: Some(PredecessorCapabilities::FIRST_WITH_KNOWN_SITES),
            known_sites: vec![diff::site(&p3, "V3 site")],
            legacy_key: Some(diff::signing_key_seed(3)),
            ..Default::default()
        };
        // V4: `GetSigningKey` exists, `GetSiteState` does not yet.
        let p4 = diff::prefix_of_seed(4);
        let v4 = diff::DelegateFixture {
            reachable: true,
            generation: Some(PredecessorCapabilities::FIRST_WITH_SIGNING_KEY),
            known_sites: vec![diff::site(&p4, "V4 site")],
            legacy_key: Some(diff::signing_key_seed(4)),
            site_states: [(p4.clone(), vec![0x44; 4])].into_iter().collect(),
            ..Default::default()
        };
        let p2 = diff::prefix_of_seed(2);
        let v5 = diff::DelegateFixture {
            reachable: true,
            supports_known_sites: true,
            legacy_key: Some(diff::signing_key_seed(2)),
            known_sites: vec![diff::site(&p2, "V5 site")],
            site_states: [(p2.clone(), vec![0xEF; 4])].into_iter().collect(),
            ..Default::default()
        };
        let fixture = diff::Fixture {
            predecessors: vec![v1, v3, v4, v5, diff::DelegateFixture::modern()],
            successor: diff::DelegateFixture::modern(),
        };
        let lineage = fixture.lineage();
        assert_eq!(
            lineage.iter().map(|e| e.generation).collect::<Vec<_>>(),
            vec![
                0,
                PredecessorCapabilities::FIRST_WITH_KNOWN_SITES,
                PredecessorCapabilities::FIRST_WITH_SIGNING_KEY,
                PredecessorCapabilities::FIRST_WITH_SITE_STATE,
                PredecessorCapabilities::FIRST_WITH_PER_PREFIX_KEY
            ]
        );
        let node = diff::FakeNode::new(&fixture);
        let mut markers = diff::MemoryMarkers::default();
        let report = diff::block_on(run_delegate_migration(
            &node,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            &lineage,
            Vec::new(),
        ));

        for (target, label) in node.log.borrow().iter() {
            if *target == diff::gen_hash(0) {
                assert_eq!(
                    *label, "GetPublicKey",
                    "V1 was sent {label}, which it cannot deserialize"
                );
            }
            if *target == diff::gen_hash(1) {
                assert!(
                    matches!(*label, "GetPublicKey" | "GetKnownSites"),
                    "V3 was sent {label}, which it cannot deserialize"
                );
            }
            if *target == diff::gen_hash(2) {
                assert!(
                    matches!(*label, "GetPublicKey" | "GetKnownSites" | "GetSigningKey"),
                    "V4 was sent {label}, which it cannot deserialize"
                );
            }
            if *target == diff::gen_hash(3) {
                assert_ne!(
                    *label, "GetSigningKeyForPrefix",
                    "V5 was sent GetSigningKeyForPrefix, which it cannot deserialize"
                );
            }
        }
        assert!(
            !report.any_unresponsive(),
            "no reachable generation may be Unresponsive for lack of a capability"
        );
        let landed = node.successor_state();
        assert_eq!(
            landed.per_prefix_keys.get(&diff::prefix_of_seed(1)),
            None,
            "V1's key has no export request; nothing may claim to recover it"
        );
        assert_eq!(
            landed.per_prefix_keys.get(&p3),
            None,
            "V3's key has no export request either"
        );
        assert_eq!(
            landed.per_prefix_keys.get(&p4),
            Some(&diff::signing_key_seed(4)),
            "V4's legacy-slot key must land"
        );
        assert!(
            !landed.site_states.contains_key(&p4),
            "V4 has no GetSiteState, so nothing may claim to recover a backup from it"
        );
        assert_eq!(
            landed.per_prefix_keys.get(&p2),
            Some(&diff::signing_key_seed(2))
        );
        assert!(
            landed.site_states.contains_key(&p2),
            "V5's backup must land"
        );
    }

    /// [`PredecessorCapabilities`]' thresholds are generation INDICES, and were
    /// established by inspecting the WASM blob behind each registry entry's
    /// `code_hash` (a one-off manual check: the blobs live only in git history
    /// of `ui/public/contracts/site_delegate.wasm`). Pin that the entries on
    /// either side of every threshold are still those blobs, so a reordered or
    /// edited registry cannot silently shift a capability onto the wrong
    /// generation.
    #[test]
    fn generation_capabilities_match_the_registry() {
        use super::super::delegate::LEGACY_DELEGATES;
        // (index, code_hash, the capabilities its WASM was observed to have:
        //  known_sites, signing_key, site_state, per_prefix_key)
        let expected = [
            (
                0,
                "2e590420a9718a6c2b358e3695ff9767726828763e781f3fbad45203952eab72",
                (false, false, false, false),
            ),
            (
                1,
                "5c0ee5d24a91122b9f17217f01ef2cb12b72d516953b081ecbe4aea71324a9f5",
                (false, false, false, false),
            ),
            (
                2,
                "1224d52d5175a937e512d8bd8c6c8a08c48f5b7c4bc7aa4e5cc1305bceb170d6",
                (true, false, false, false),
            ),
            (
                3,
                "c33f9f25daf4b62927f0100081fa057999de7dae62e6a017b8ea36d05292f8ad",
                (true, true, false, false),
            ),
            (
                4,
                "9694b6c553a83696932b479f0662a7181de7008a430f831d6773c4ce70575c0f",
                (true, true, true, false),
            ),
            (
                5,
                "5cac3e5ba33c3995536456dde35d027e23ed9cd5969e0b43b5d904843dddd0e4",
                (true, true, true, false),
            ),
            (
                6,
                "eb5396ef340832847151d1339e676b57ca79968ae498fa67951d280b1f5b9231",
                (true, true, true, false),
            ),
            (
                7,
                "8a78b8b529aabfa2e160a9ef0c5754aa20d527ee5babaa1951d56ac69082dcda",
                (true, true, true, true),
            ),
            (
                8,
                "b7179907eb526754148c60fe9281070c4d8e629a824281455511881b3ee4c807",
                (true, true, true, true),
            ),
            (
                9,
                "4d576358229eed2ea567d8c3275776f584a0a66f41b4b05058644da4d4fc56aa",
                (true, true, true, true),
            ),
        ];
        for (index, code_hash, (known_sites, signing_key, site_state, per_prefix_key)) in expected {
            assert_eq!(
                hex::encode(LEGACY_DELEGATES[index].1),
                code_hash,
                "legacy delegate generation {index} is no longer the WASM the \
                 capability thresholds were measured on"
            );
            assert_eq!(
                PredecessorCapabilities::of_generation(index as u32),
                PredecessorCapabilities {
                    known_sites,
                    signing_key,
                    site_state,
                    per_prefix_key,
                },
                "generation {index}'s capabilities"
            );
        }
    }

    /// The capability map is keyed by the lineage entry's DELEGATE key, which
    /// is what the library hands `fetch_secrets`. In production that is
    /// `BLAKE3(code_hash)`, not the code hash (the test fixtures use one value
    /// for both, so they cannot tell the difference). A wrong key would fall
    /// through to the all-capable default and send V1–V7 requests they cannot
    /// deserialize, which is the permanent-`Unresponsive` failure.
    #[test]
    fn capabilities_are_keyed_by_the_real_delegate_key() {
        use super::super::delegate::LEGACY_DELEGATES;
        let lineage = delta_delegate_lineage(LEGACY_DELEGATES);
        let node = diff::FakeNode::new(&diff::Fixture::default());
        let reader = DeltaPredecessorIo::new(&node, Vec::new(), &lineage);
        for entry in &lineage {
            assert_ne!(entry.delegate_key, entry.code_hash);
            let key = DelegateKey::new(
                entry.delegate_key,
                freenet_stdlib::prelude::CodeHash::new(entry.code_hash),
            );
            assert_eq!(
                reader.capabilities_of(&key),
                PredecessorCapabilities::of_generation(entry.generation),
                "generation {}",
                entry.generation
            );
        }
    }

    /// A sub-request that fails part-way through the per-site loop (here the
    /// SECOND prefix's backup) must still fail the whole fetch: the first
    /// prefix's items alone are a partial export.
    #[test]
    fn a_failure_part_way_through_the_per_site_loop_fails_the_fetch() {
        let (fixture, p1, p2) = full_predecessor_fixture();
        let node = diff::FakeNode::new(&fixture);
        let predecessor = diff::delegate_key(diff::gen_hash(0));
        let predecessor_bytes = predecessor.bytes().to_vec();
        let p1_for_silence = p1.clone();
        let channel = SilencingChannel {
            inner: &node,
            silence: |target: &DelegateKey, request: &DelegateRequest| {
                target.bytes() == predecessor_bytes.as_slice()
                    && matches!(request, DelegateRequest::GetSiteState { prefix } if *prefix == p1_for_silence)
            },
        };
        let mut markers = diff::MemoryMarkers::default();
        let report = diff::block_on(run_delegate_migration(
            &channel,
            &mut markers,
            diff::delegate_key(diff::successor_key_bytes()),
            &fixture.lineage(),
            // p2 is known locally, so it is probed FIRST (extra prefixes
            // seed the list) and fully answered; p1, listed by the
            // predecessor, comes second and its backup goes unanswered.
            vec![p2.clone()],
        ));
        assert!(report.any_unresponsive());
        assert!(!matches!(
            markers.load(&predecessor).unwrap(),
            Some(MigrationMarker::Done { .. })
        ));
        // Every other request was answered, so `Unresponsive` here can only
        // come from the second prefix's silenced backup: the loop reached it.
    }

    /// A timed-out await must stop competing for replies. Left parked, it
    /// swallowed the next matching reply, which could belong to a live await
    /// (turning one timeout into two).
    #[test]
    fn a_timed_out_await_does_not_swallow_a_later_reply() {
        let registry = correlation::PendingRegistry::new();
        let target = diff::delegate_key([0x55; 32]);
        let stale = registry
            .register(&target, &DelegateRequest::GetKnownSites)
            .expect("protocol request");
        correlation::mark_timed_out(&stale);
        let live = registry
            .register(&target, &DelegateRequest::GetKnownSites)
            .expect("protocol request");
        assert!(registry.offer(&target, &DelegateResponse::KnownSites(Vec::new())));
        assert!(
            diff::block_on(correlation::ReplyFuture { slot: live }).is_some(),
            "the live await must receive the reply, not the timed-out one"
        );
        assert_eq!(registry.pending_len(), 0);
    }

    /// The V1–V5 signing-key absence wording is narrowed like the current
    /// one: it answers signing-key and public-key awaits only. Matching any
    /// kind let a concurrent sweep probe's "no key" resolve an awaited export
    /// sub-request, failing a healthy predecessor's fetch for that load.
    #[test]
    fn the_v1_v5_signing_key_absence_only_answers_signing_key_awaits() {
        let registry = correlation::PendingRegistry::new();
        let target = diff::delegate_key([0x66; 32]);
        let reply = DelegateResponse::Error(correlation::ERR_NO_SIGNING_KEY_V1_V5.into());
        for request in [
            DelegateRequest::GetKnownSites,
            DelegateRequest::GetSiteState {
                prefix: "abc".into(),
            },
        ] {
            let _slot = registry.register(&target, &request).expect("protocol");
            assert!(
                !registry.offer(&target, &reply),
                "{request:?} must not be answered by a signing-key absence"
            );
            registry.offer(&target, &DelegateResponse::KnownSites(Vec::new()));
            registry.offer(
                &target,
                &DelegateResponse::SiteState {
                    prefix: "abc".into(),
                    state_bytes: Vec::new(),
                },
            );
        }
        for request in [
            DelegateRequest::GetPublicKey,
            DelegateRequest::GetSigningKey,
        ] {
            let _slot = registry.register(&target, &request).expect("protocol");
            assert!(
                registry.offer(&target, &reply),
                "{request:?} must still be answered by it"
            );
        }
    }

    #[test]
    fn abort_all_wakes_and_marks_pending_slot_aborted() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::task::{Context, Poll, Wake, Waker};

        struct ReentrantCountingWaker {
            wakes: AtomicUsize,
            slot: correlation::Slot,
        }
        // SAFETY: single-threaded unit test; `Slot` (`Rc<RefCell<_>>`) is only
        // accessed on this thread. Re-entering `is_aborted(&slot)` inside
        // `wake()` panics with `BorrowMutError` if `abort_all` ever holds a
        // `RefMut` borrow across `waker.wake()`.
        struct LocalWaker(ReentrantCountingWaker);
        unsafe impl Send for LocalWaker {}
        unsafe impl Sync for LocalWaker {}
        impl Wake for LocalWaker {
            fn wake(self: Arc<Self>) {
                self.0.wakes.fetch_add(1, Ordering::SeqCst);
                assert!(correlation::is_aborted(&self.0.slot));
            }
        }

        let registry = correlation::PendingRegistry::new();
        let target_a = diff::delegate_key([0x77; 32]);
        let target_b = diff::delegate_key([0x78; 32]);
        let unrelated = diff::delegate_key([0x79; 32]);
        let slot_a = registry
            .register(&target_a, &DelegateRequest::GetPublicKey)
            .expect("protocol");
        let slot_b = registry
            .register(&target_b, &DelegateRequest::GetKnownSites)
            .expect("protocol");
        assert_eq!(registry.pending_len(), 2);
        assert!(registry.has_pending_for(&target_a));
        assert!(
            !registry.has_pending_for(&unrelated),
            "has_pending_for must filter by target key"
        );

        // Verify a timed-out slot still parked in `pending` reports false for
        // `has_pending_for` before any `offer()` purges it.
        let timed_target = diff::delegate_key([0x7a; 32]);
        let timed_slot = registry
            .register(&timed_target, &DelegateRequest::GetPublicKey)
            .expect("protocol");
        assert!(registry.has_pending_for(&timed_target));
        correlation::mark_timed_out(&timed_slot);
        assert!(
            !registry.has_pending_for(&timed_target),
            "timed-out slot must not count as pending"
        );

        // Poll both futures FIRST so their wakers are actually parked in the
        // slots — without polling first, `abort_all()` never exercises
        // `waker.wake()`.
        let counter_a = Arc::new(LocalWaker(ReentrantCountingWaker {
            wakes: AtomicUsize::new(0),
            slot: slot_a.clone(),
        }));
        let counter_b = Arc::new(LocalWaker(ReentrantCountingWaker {
            wakes: AtomicUsize::new(0),
            slot: slot_b.clone(),
        }));
        let waker_a = Waker::from(counter_a.clone());
        let waker_b = Waker::from(counter_b.clone());
        let mut fut_a = correlation::ReplyFuture {
            slot: slot_a.clone(),
        };
        let mut fut_b = correlation::ReplyFuture {
            slot: slot_b.clone(),
        };
        assert!(matches!(
            Pin::new(&mut fut_a).poll(&mut Context::from_waker(&waker_a)),
            Poll::Pending
        ));
        assert!(matches!(
            Pin::new(&mut fut_b).poll(&mut Context::from_waker(&waker_b)),
            Poll::Pending
        ));

        registry.abort_all();
        assert_eq!(registry.pending_len(), 0);
        assert!(!registry.has_pending_for(&target_a));
        assert!(correlation::is_aborted(&slot_a));
        assert!(correlation::is_aborted(&slot_b));
        assert_eq!(
            counter_a.0.wakes.load(Ordering::SeqCst),
            1,
            "abort_all must wake parked waiter A"
        );
        assert_eq!(
            counter_b.0.wakes.load(Ordering::SeqCst),
            1,
            "abort_all must wake parked waiter B"
        );

        // Late timeout or late reply after abort must be harmless no-ops.
        correlation::mark_timed_out(&slot_a);
        assert!(!registry.offer(&target_b, &DelegateResponse::KnownSites(Vec::new())));

        assert!(matches!(
            Pin::new(&mut fut_a).poll(&mut Context::from_waker(&waker_a)),
            Poll::Ready(None)
        ));
        assert!(matches!(
            Pin::new(&mut fut_b).poll(&mut Context::from_waker(&waker_b)),
            Poll::Ready(None)
        ));
    }

    /// A slot aborted in place via `mark_aborted` (e.g. suspend timer drift or
    /// send failure without a full disconnect) stays parked in `pending` until
    /// pruned. `offer()` must prune `aborted` slots alongside `timed_out` ones
    /// so a dead aborted slot can never swallow a later live reply.
    #[test]
    fn an_aborted_await_does_not_swallow_a_later_reply() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::task::{Context, Poll, Wake, Waker};

        struct ReentrantAbortWaker {
            wakes: AtomicUsize,
            slot: correlation::Slot,
        }
        struct LocalAbortWaker(ReentrantAbortWaker);
        unsafe impl Send for LocalAbortWaker {}
        unsafe impl Sync for LocalAbortWaker {}
        impl Wake for LocalAbortWaker {
            fn wake(self: Arc<Self>) {
                self.0.wakes.fetch_add(1, Ordering::SeqCst);
                // Re-entering `slot.borrow()` inside `wake()` panics with
                // `BorrowMutError` if `mark_aborted` holds a `RefMut` across `wake()`.
                assert!(correlation::is_aborted(&self.0.slot));
            }
        }

        let registry = correlation::PendingRegistry::new();
        let target = diff::delegate_key([0x7b; 32]);
        let stale = registry
            .register(&target, &DelegateRequest::GetPublicKey)
            .expect("protocol");

        let counter = Arc::new(LocalAbortWaker(ReentrantAbortWaker {
            wakes: AtomicUsize::new(0),
            slot: stale.clone(),
        }));
        let waker = Waker::from(counter.clone());
        let mut stale_fut = correlation::ReplyFuture {
            slot: stale.clone(),
        };
        assert!(matches!(
            Pin::new(&mut stale_fut).poll(&mut Context::from_waker(&waker)),
            Poll::Pending
        ));

        correlation::mark_aborted(&stale);
        assert_eq!(counter.0.wakes.load(Ordering::SeqCst), 1);
        assert!(!registry.has_pending_for(&target));
        assert!(matches!(
            Pin::new(&mut stale_fut).poll(&mut Context::from_waker(&waker)),
            Poll::Ready(None)
        ));

        let live = registry
            .register(&target, &DelegateRequest::GetPublicKey)
            .expect("protocol");
        assert!(registry.has_pending_for(&target));
        assert!(registry.offer(
            &target,
            &DelegateResponse::Error(correlation::ERR_NO_SIGNING_KEY.into()),
        ));
        assert_eq!(registry.pending_len(), 0);
        assert!(
            diff::block_on(correlation::ReplyFuture { slot: live }).is_some(),
            "a live await must receive the reply instead of a suspend-aborted dead slot stealing it"
        );
    }

    #[test]
    fn report_may_seal_page_load_rejects_retryable_and_accepts_uninstalled() {
        use freenet_migrate::{ImportTally, PredecessorMigration, WriterFailure, WriterStage};

        let key = diff::delegate_key([0x55; 32]);
        let make_report = |predecessors| DelegateMigrationReport { predecessors };

        // Healthy run where uninstalled generations timed out cleanly (error: None)
        // and were NOT observed responding in the legacy sweep.
        let healthy = make_report(vec![
            PredecessorMigration::Imported {
                key: key.clone(),
                generation: 9,
                tally: ImportTally::default(),
            },
            PredecessorMigration::NoData {
                key: key.clone(),
                generation: 8,
            },
            PredecessorMigration::AlreadyMigrated {
                key: key.clone(),
                generation: 7,
            },
            PredecessorMigration::Superseded {
                key: key.clone(),
                generation: 5,
            },
            PredecessorMigration::Unresponsive {
                key: key.clone(),
                generation: 6,
                error: None,
            },
        ]);
        assert!(report_may_seal_page_load(&healthy, 0));
        // Positive non-zero mask: settled generations (8, 9) WERE observed
        // responding while unobserved generation 6 is genuinely uninstalled.
        // Ensures the bitmask check tests the specific generation bit rather
        // than rejecting every non-zero mask.
        assert!(
            report_may_seal_page_load(&healthy, (1u64 << 9) | (1u64 << 8)),
            "settled generations in observed_legacy_mask must not block sealing unobserved uninstalled generations"
        );

        // If generation 6 WAS observed responding on this node, its `error: None`
        // silence in `SECRET_MIGRATION` was transient congestion — MUST NOT seal.
        assert!(
            !report_may_seal_page_load(&healthy, 1u64 << 6),
            "must not seal when a generation proved installed timed out in secret migration"
        );

        // Mixed multi-predecessor negative cases (so mutating `.all` to `.any`
        // fails every assertion below).
        let settled = PredecessorMigration::Imported {
            key: key.clone(),
            generation: 8,
            tally: ImportTally::default(),
        };

        // Executable predecessor whose export sub-request failed or timed out
        // carries `error: Some(...)` — MUST NOT seal.
        assert!(!report_may_seal_page_load(
            &make_report(vec![
                settled.clone(),
                PredecessorMigration::Unresponsive {
                    key: key.clone(),
                    generation: 9,
                    error: Some("NoReply(\"GetSigningKey\")".into()),
                },
            ]),
            0,
        ));

        // Successor writer unavailable — MUST NOT seal.
        assert!(!report_may_seal_page_load(
            &make_report(vec![
                settled.clone(),
                PredecessorMigration::WriterUnavailable {
                    key: key.clone(),
                    generation: 9,
                    failure: WriterFailure {
                        stage: WriterStage::ReadMarker,
                        error: "transport".into(),
                    },
                },
            ]),
            0,
        ));

        // Incomplete with a retryable item failure — MUST NOT seal.
        assert!(!report_may_seal_page_load(
            &make_report(vec![
                settled.clone(),
                PredecessorMigration::Incomplete {
                    key: key.clone(),
                    generation: 9,
                    tally: ImportTally {
                        failed: 1,
                        ..ImportTally::default()
                    },
                    failure: Some(WriterFailure {
                        stage: WriterStage::Item,
                        error: "NoAck".into(),
                    }),
                },
            ]),
            0,
        ));

        // Incomplete with withheld items (`failure: None`) — MUST NOT seal.
        assert!(!report_may_seal_page_load(
            &make_report(vec![
                settled.clone(),
                PredecessorMigration::Incomplete {
                    key: key.clone(),
                    generation: 9,
                    tally: ImportTally {
                        withheld: 1,
                        ..ImportTally::default()
                    },
                    failure: None,
                },
            ]),
            0,
        ));

        // Incomplete with a flush/marker failure even if item tally is clean — MUST NOT seal.
        for stage in [
            WriterStage::BeginMarker,
            WriterStage::Flush,
            WriterStage::CompleteMarker,
        ] {
            assert!(!report_may_seal_page_load(
                &make_report(vec![
                    settled.clone(),
                    PredecessorMigration::Incomplete {
                        key: key.clone(),
                        generation: 9,
                        tally: ImportTally::default(),
                        failure: Some(WriterFailure {
                            stage,
                            error: "writer failed".into(),
                        }),
                    },
                ]),
                0,
            ));
        }

        // Incomplete whose ONLY blemish is a permanent item rejection (will
        // never succeed on retry) — may seal so it doesn't spin forever.
        assert!(report_may_seal_page_load(
            &make_report(vec![
                settled,
                PredecessorMigration::Incomplete {
                    key,
                    generation: 9,
                    tally: ImportTally {
                        rejected: 1,
                        ..ImportTally::default()
                    },
                    failure: Some(WriterFailure {
                        stage: WriterStage::Item,
                        error: "malformed".into(),
                    }),
                },
            ]),
            0,
        ));
    }

    #[test]
    fn mid_walk_transport_disconnect_does_not_seal_interrupted_predecessor() {
        struct DisconnectChannel {
            calls: std::cell::Cell<usize>,
            fail_from_call: usize,
            pred_key: DelegateKey,
        }

        impl DeltaDelegateChannel for DisconnectChannel {
            type Error = &'static str;

            async fn request(
                &self,
                target: &DelegateKey,
                request: DelegateRequest,
            ) -> Result<Option<DelegateResponse>, Self::Error> {
                let n = self.calls.get();
                self.calls.set(n + 1);
                if n < self.fail_from_call
                    && target == &self.pred_key
                    && matches!(request, DelegateRequest::GetPublicKey)
                {
                    return Ok(Some(DelegateResponse::Error(
                        correlation::ERR_NO_SIGNING_KEY.into(),
                    )));
                }
                Err("disconnected")
            }
        }

        let successor = diff::delegate_key([0x99; 32]);
        let pred_v10 = diff::delegate_key([0x88; 32]);
        let pred_v9 = diff::delegate_key([0x87; 32]);
        let lineage = vec![
            DelegateLineageEntry {
                generation: 8,
                code_hash: [0x87; 32],
                delegate_key: [0x87; 32],
                irregular_key: false,
                note: "v9",
            },
            DelegateLineageEntry {
                generation: 9,
                code_hash: [0x88; 32],
                delegate_key: [0x88; 32],
                irregular_key: false,
                note: "v10",
            },
        ];

        // Case 1: disconnect during `fetch_secrets` (after `probe_executable` succeeded).
        // Case 2: disconnect during `probe_executable` itself (`fail_from_call = 0`).
        for fail_from_call in [1usize, 0usize] {
            let channel = DisconnectChannel {
                calls: std::cell::Cell::new(0),
                fail_from_call,
                pred_key: pred_v10.clone(),
            };
            let mut markers = diff::MemoryMarkers::default();
            let report = diff::block_on(run_delegate_migration(
                &channel,
                &mut markers,
                successor.clone(),
                &lineage,
                Vec::new(),
            ));

            assert!(
                !report_may_seal_page_load(&report, 0),
                "fail_from_call={fail_from_call}: transport disconnect must NOT seal page-load completion"
            );
            assert!(
                report.predecessors.iter().all(|p| matches!(
                    p,
                    freenet_migrate::PredecessorMigration::Unresponsive {
                        error: Some(_),
                        ..
                    }
                )),
                "fail_from_call={fail_from_call}: every disconnected predecessor must record error: Some(_)"
            );
            assert!(
                markers.load(&pred_v10).unwrap().is_none(),
                "interrupted predecessor must not earn a Done marker"
            );
            assert!(
                markers.load(&pred_v9).unwrap().is_none(),
                "unreached predecessor after disconnect must not earn a Done marker"
            );
        }
    }

    /// `wasm_transport::WasmChannel` is wasm-only; pin that `request` checks
    /// `secret_migration_generation_is_current` before registering/sending and
    /// after `.await`, checks `correlation::is_aborted(&slot)`, detects timer
    /// suspend drift via `mark_aborted`, and that `BrowserMarkers` reads AND
    /// writes the thread-local `IN_MEMORY_MARKERS`.
    #[test]
    fn wasm_transport_disconnect_and_page_lifetime_markers_are_wired() {
        let src = include_str!("delegate_migration.rs");
        let prod = &src[..src
            .find(&format!("{}{}", "#[cfg(test)]\nmod ", "tests"))
            .expect("test module marker")];
        let wasm_mod = prod
            .split("pub mod wasm_transport {")
            .nth(1)
            .expect("wasm_transport module must exist");

        let gen_check = format!(
            "{}{}",
            "secret_migration_generation_is_", "current(generation)"
        );
        assert_eq!(
            wasm_mod.matches(&gen_check).count(),
            2,
            "WasmChannel::request must check secret_migration_generation_is_current both before sending and after awaiting"
        );
        assert!(
            wasm_mod.contains(&format!("{}{}", "correlation::is_", "aborted(&slot)")),
            "WasmChannel::request must treat an aborted slot as ChannelDisconnected"
        );
        assert!(
            wasm_mod.contains(&format!("{}{}", "correlation::mark_", "aborted(&slot)"))
                && wasm_mod.contains(&format!("{}{}", "SUSPEND_DRIFT_", "ALLOWANCE_MS"))
                && wasm_mod.contains(&format!("{}{}", "js_sys::Date::", "now()")),
            "arm_timeout must detect suspend timer drift via Date::now() and SUSPEND_DRIFT_ALLOWANCE_MS and call mark_aborted"
        );
        assert!(
            wasm_mod.contains(&format!(
                "{}{}",
                "correlation::mark_", "aborted(&abort_slot)"
            )),
            "send must abort the slot on send failure"
        );
        let load_fn = wasm_mod
            .split("fn load(")
            .nth(1)
            .expect("BrowserMarkers::load must exist");
        let load_fn = &load_fn[..load_fn
            .find("\n        fn store(")
            .expect("store follows load")];
        let mem_at = load_fn
            .find(&format!("{}{}", "IN_MEMORY_", "MARKERS.with("))
            .expect("BrowserMarkers::load must read IN_MEMORY_MARKERS");
        let ls_at = load_fn
            .find(&format!("{}{}", "local_", "storage()"))
            .expect("BrowserMarkers::load must fall back to localStorage");
        assert!(
            mem_at < ls_at,
            "BrowserMarkers::load must check IN_MEMORY_MARKERS before localStorage so a fresher in-memory marker is never shadowed"
        );
        assert!(
            wasm_mod
                .matches(&format!("{}{}", "IN_MEMORY_", "MARKERS.with("))
                .count()
                >= 2,
            "BrowserMarkers must BOTH load from and store into thread_local IN_MEMORY_MARKERS"
        );
    }
}
