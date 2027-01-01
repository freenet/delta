#![allow(unexpected_cfgs)]

use ciborium::{de::from_reader, ser::into_writer};
use delta_core::{DelegateRequest, DelegateResponse, Page, SignedConfig, SignedPageDeletion};
use delta_delegate_protocol::{KeySource, SiteAction, SiteReply, SiteRequest};
use delta_site_v2::{seed_from_v1, SiteDelta, SiteSigner};
use ed25519_dalek::SigningKey;
use freenet_stdlib::prelude::{
    delegate, ApplicationMessage, DelegateCtx, DelegateError, DelegateInterface,
    InboundDelegateMsg, MessageOrigin, OutboundDelegateMsg, Parameters,
};

const LEGACY_SIGNING_KEY: &str = "delta:signing_key";
const KNOWN_SITES_STORAGE_KEY: &str = "delta:known_sites";

/// The web addresses of Delta, the only app this delegate serves: the one it
/// was first published at, and the one it will move to, which is made from
/// post-quantum keys (freenet/freenet-core#6568). Both reach the same secrets.
/// They are also in `published-contract/`.
const DELTA_APPS: [&str; 2] = [
    "EqJ5YpEEV3XLqEvKWLQHFhGAac2qXzSUoE6k2zbdnXBr",
    "A8H3w4V798ZZJRhGHsq9cnmX9ZtR2Y37p7GHJBn7gB4K",
];

fn signing_key_for_prefix(prefix: &str) -> String {
    format!("delta:signing_key:{prefix}")
}

pub struct SiteDelegate;

#[delegate]
impl DelegateInterface for SiteDelegate {
    fn process(
        ctx: &mut DelegateCtx,
        _parameters: Parameters<'static>,
        origin: Option<MessageOrigin>,
        message: InboundDelegateMsg,
    ) -> Result<Vec<OutboundDelegateMsg>, DelegateError> {
        // `MessageOrigin` became `#[non_exhaustive]` in freenet-stdlib
        // 0.5.0 when the `Delegate(DelegateKey)` variant was introduced
        // for inter-delegate attestation. The site delegate is driven
        // exclusively by the Delta web app via `MessageOrigin::WebApp` —
        // inter-delegate calls are not a supported authorization path, so
        // any `Delegate(..)` origin is rejected. The trailing wildcard
        // guards against future variants.
        match origin {
            Some(MessageOrigin::WebApp(app)) if DELTA_APPS.contains(&app.encode().as_str()) => {}
            Some(MessageOrigin::WebApp(app)) => {
                return Err(DelegateError::Other(format!(
                    "site-delegate serves only Delta (caller: {app})"
                )));
            }
            Some(MessageOrigin::Delegate(caller)) => {
                return Err(DelegateError::Other(format!(
                    "site-delegate does not accept inter-delegate calls (caller: {caller})"
                )));
            }
            None => {
                return Err(DelegateError::Other("missing message origin".to_string()));
            }
            _ => {
                return Err(DelegateError::Other(
                    "unknown MessageOrigin variant — \
                     site-delegate must be rebuilt against a newer freenet-stdlib"
                        .into(),
                ));
            }
        }

        match message {
            InboundDelegateMsg::ApplicationMessage(app_msg) => {
                if app_msg.processed {
                    return Err(DelegateError::Other(
                        "cannot process already processed message".into(),
                    ));
                }
                handle_app_message(ctx, app_msg)
            }
            other => Err(DelegateError::Other(format!(
                "unexpected message type: {other:?}"
            ))),
        }
    }
}

fn handle_app_message(
    ctx: &mut DelegateCtx,
    msg: ApplicationMessage,
) -> Result<Vec<OutboundDelegateMsg>, DelegateError> {
    let request: DelegateRequest = match from_reader(msg.payload.as_slice()) {
        Ok(request) => request,
        Err(e) => match from_reader::<SiteRequest, _>(msg.payload.as_slice()) {
            Ok(request) => return reply(&answer_site_request(ctx, request)),
            Err(_) => {
                return Err(DelegateError::Other(format!(
                    "failed to deserialize request: {e}"
                )))
            }
        },
    };

    let response = match request {
        DelegateRequest::StoreSigningKey { key_bytes, prefix } => {
            if key_bytes.len() != 32 {
                DelegateResponse::Error("signing key must be 32 bytes".into())
            } else {
                let storage_key = match &prefix {
                    Some(p) => signing_key_for_prefix(p),
                    None => LEGACY_SIGNING_KEY.to_string(),
                };
                stored(
                    Secrets::write(ctx, &storage_key, &key_bytes),
                    DelegateResponse::KeyStored,
                )
            }
        }

        DelegateRequest::SignPage {
            page_id,
            title,
            content,
            updated_at,
            order,
            prefix,
        } => match load_signing_key(ctx, prefix.as_deref()) {
            Ok(key) => {
                let page = Page::new_with_order(page_id, title, content, updated_at, order, &key);
                DelegateResponse::SignedPage { page_id, page }
            }
            Err(e) => DelegateResponse::Error(e),
        },

        DelegateRequest::SignPageDeletion {
            page_id,
            deleted_at,
            prefix,
        } => match load_signing_key(ctx, prefix.as_deref()) {
            Ok(key) => {
                let deletion = SignedPageDeletion::new(page_id, deleted_at, &key);
                DelegateResponse::SignedDeletion(deletion)
            }
            Err(e) => DelegateResponse::Error(e),
        },

        DelegateRequest::SignConfig { config, prefix } => {
            match load_signing_key(ctx, prefix.as_deref()) {
                Ok(key) => {
                    let signed = SignedConfig::new(config, &key);
                    DelegateResponse::SignedConfig(signed)
                }
                Err(e) => DelegateResponse::Error(e),
            }
        }

        DelegateRequest::GetPublicKey => match load_signing_key(ctx, None) {
            Ok(key) => DelegateResponse::PublicKey(key.verifying_key()),
            Err(e) => DelegateResponse::Error(e),
        },

        DelegateRequest::GetSigningKey => match load_signing_key(ctx, None) {
            Ok(key) => DelegateResponse::SigningKey(key.to_bytes().to_vec()),
            Err(e) => DelegateResponse::Error(e),
        },

        DelegateRequest::GetSigningKeyForPrefix { prefix } => {
            match load_signing_key(ctx, Some(prefix.as_str())) {
                Ok(key) => DelegateResponse::SigningKey(key.to_bytes().to_vec()),
                Err(e) => DelegateResponse::Error(e),
            }
        }

        DelegateRequest::StoreKnownSites { sites } => {
            let mut buf = Vec::new();
            into_writer(&sites, &mut buf)
                .map_err(|e| DelegateError::Other(format!("CBOR serialization: {e}")))?;
            stored(
                Secrets::write(ctx, KNOWN_SITES_STORAGE_KEY, &buf),
                DelegateResponse::SitesStored,
            )
        }

        DelegateRequest::GetKnownSites => {
            if let Some(data) = ctx.get_secret(KNOWN_SITES_STORAGE_KEY.as_bytes()) {
                match from_reader::<Vec<delta_core::KnownSiteRecord>, _>(data.as_slice()) {
                    Ok(sites) => DelegateResponse::KnownSites(sites),
                    Err(e) => DelegateResponse::Error(format!("deserialize known sites: {e}")),
                }
            } else {
                DelegateResponse::KnownSites(Vec::new())
            }
        }

        DelegateRequest::StoreSiteState {
            prefix,
            state_bytes,
        } => {
            let key = format!("delta:site_state:{prefix}");
            stored(
                Secrets::write(ctx, &key, &state_bytes),
                DelegateResponse::SiteStateStored,
            )
        }

        DelegateRequest::GetSiteState { prefix } => {
            let key = format!("delta:site_state:{prefix}");
            if let Some(data) = ctx.get_secret(key.as_bytes()) {
                DelegateResponse::SiteState {
                    prefix,
                    state_bytes: data,
                }
            } else {
                DelegateResponse::Error(format!("no backed-up state for site {prefix}"))
            }
        }
    };

    reply(&response)
}

/// `response`, if the node did store the secret.
fn stored(ok: bool, response: DelegateResponse) -> DelegateResponse {
    if ok {
        response
    } else {
        DelegateResponse::Error("the node could not store this".into())
    }
}

fn reply<T: serde::Serialize>(response: &T) -> Result<Vec<OutboundDelegateMsg>, DelegateError> {
    let mut payload = Vec::new();
    into_writer(response, &mut payload)
        .map_err(|e| DelegateError::Other(format!("failed to serialize response: {e}")))?;

    Ok(vec![OutboundDelegateMsg::ApplicationMessage(
        ApplicationMessage::new(payload).processed(true),
    )])
}

/// The delegate's stored secrets, so that tests can use a map.
trait Secrets {
    fn read(&self, name: &str) -> Option<Vec<u8>>;
    #[must_use]
    fn write(&mut self, name: &str, value: &[u8]) -> bool;
}

impl Secrets for DelegateCtx {
    fn read(&self, name: &str) -> Option<Vec<u8>> {
        self.get_secret(name.as_bytes())
    }
    fn write(&mut self, name: &str, value: &[u8]) -> bool {
        self.set_secret(name.as_bytes(), value)
    }
}

fn answer_site_request(secrets: &mut impl Secrets, request: SiteRequest) -> SiteReply {
    SiteReply {
        request_id: request.request_id,
        result: match request.action {
            SiteAction::AddSiteKey(source) => add_site_key(secrets, source),
            SiteAction::SignRecords {
                site,
                config,
                pages,
            } => load_site_signer(secrets, &site).and_then(|signer| {
                let mut signed = SiteDelta {
                    owner: Some(signer.owner().clone()),
                    config: config.map(|c| signer.sign_config(c)).transpose()?,
                    ..Default::default()
                };
                for page in pages {
                    let record = signer.sign_page(page.id, page.stamp, page.body)?;
                    signed.pages.insert(page.id, record);
                }
                Ok(signed)
            }),
        },
    }
}

fn add_site_key(secrets: &mut impl Secrets, source: KeySource) -> Result<SiteDelta, String> {
    let secret = match source {
        KeySource::Secret(secret) => *secret.bytes()?,
        KeySource::OldSite { address, owner } => {
            let bytes = select_key_bytes(Some(&address), |name| secrets.read(name));
            let key = parse_signing_key(&bytes.ok_or("no signing key stored for this site")?)?;
            // The single slot of old versions may hold another site's key.
            if delta_core::pubkey_to_prefix(&key.verifying_key()) != address {
                return Err("no signing key stored for this site".into());
            }
            if key.verifying_key().to_bytes() != owner {
                return Err(
                    "the key on this device is not the one of this copy of the site".into(),
                );
            }
            key.to_bytes()
        }
    };
    let signer = SiteSigner::from_seed(&seed_from_v1(&secret))?;
    let slot = signing_key_for_prefix(&signer.site().to_string());
    if !secrets.write(&slot, &secret) {
        return Err("the node could not store the site's key".into());
    }
    Ok(SiteDelta {
        owner: Some(signer.owner().clone()),
        ..Default::default()
    })
}

/// The signer for the second-format site at `site`, never for another one.
fn load_site_signer(secrets: &impl Secrets, site: &str) -> Result<SiteSigner, String> {
    let bytes = secrets
        .read(&signing_key_for_prefix(site))
        .ok_or("no signing key stored for this site")?;
    let secret = parse_signing_key(&bytes)?.to_bytes();
    let signer = SiteSigner::from_seed(&seed_from_v1(&secret))?;
    if signer.site().to_string() != site {
        return Err("the key stored for this site belongs to another one".into());
    }
    Ok(signer)
}

/// Load a signing key. Tries per-prefix first, then falls back to legacy single-key storage.
fn load_signing_key(ctx: &mut DelegateCtx, prefix: Option<&str>) -> Result<SigningKey, String> {
    let key_bytes = select_key_bytes(prefix, |name| ctx.get_secret(name.as_bytes()))
        .ok_or_else(|| "no signing key stored -- store key first".to_string())?;
    parse_signing_key(&key_bytes)
}

/// Key-selection policy for `load_signing_key`, extracted so it can be
/// unit-tested without a `DelegateCtx`.
///
/// The pre-V7 bug was that `GetSigningKey` had no prefix, so this function
/// (effectively) was always called with `prefix = None` from the export
/// path, silently returning the legacy single-key slot regardless of which
/// site was being exported. The priority must be: per-prefix key wins
/// when available; fall back to legacy only when no per-prefix key is
/// stored (or when no prefix was supplied at all).
fn select_key_bytes<F>(prefix: Option<&str>, mut read: F) -> Option<Vec<u8>>
where
    F: FnMut(&str) -> Option<Vec<u8>>,
{
    if let Some(p) = prefix {
        if let Some(bytes) = read(&signing_key_for_prefix(p)) {
            return Some(bytes);
        }
    }
    read(LEGACY_SIGNING_KEY)
}

fn parse_signing_key(key_bytes: &[u8]) -> Result<SigningKey, String> {
    let key_array: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| "stored key is not 32 bytes".to_string())?;
    Ok(SigningKey::from_bytes(&key_array))
}

#[cfg(test)]
mod tests {
    use super::*;
    use freenet_stdlib::prelude::ContractInstanceId;
    use std::collections::HashMap;

    fn store(entries: &[(&str, Vec<u8>)]) -> HashMap<String, Vec<u8>> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn per_prefix_key_wins_when_both_slots_populated() {
        // Regression test for the pre-V7 bug: when both per-prefix and
        // legacy slots hold keys, the per-prefix key must win so that
        // export returns the key matching the site's owner_pubkey.
        let per_prefix_bytes = vec![1u8; 32];
        let legacy_bytes = vec![2u8; 32];
        let store = store(&[
            (
                signing_key_for_prefix("abcdef1234").as_str(),
                per_prefix_bytes.clone(),
            ),
            (LEGACY_SIGNING_KEY, legacy_bytes),
        ]);

        let got = select_key_bytes(Some("abcdef1234"), |name| store.get(name).cloned());
        assert_eq!(got, Some(per_prefix_bytes));
    }

    #[test]
    fn falls_back_to_legacy_when_no_prefix_provided() {
        let legacy_bytes = vec![9u8; 32];
        let store = store(&[(LEGACY_SIGNING_KEY, legacy_bytes.clone())]);
        let got = select_key_bytes(None, |name| store.get(name).cloned());
        assert_eq!(got, Some(legacy_bytes));
    }

    #[test]
    fn falls_back_to_legacy_when_per_prefix_empty() {
        // Useful for users migrating from V1–V6: they have a key in the
        // legacy slot but no per-prefix entry yet. The delegate should
        // still return that key on signing requests.
        let legacy_bytes = vec![5u8; 32];
        let store = store(&[(LEGACY_SIGNING_KEY, legacy_bytes.clone())]);
        let got = select_key_bytes(Some("abcdef1234"), |name| store.get(name).cloned());
        assert_eq!(got, Some(legacy_bytes));
    }

    #[test]
    fn per_prefix_only_key_is_missed_by_blind_probe_but_found_by_prefix_probe() {
        // End-to-end reproduction of Bug 2 at the delegate boundary. A site
        // created under delegate V6+ stores its signing key ONLY in the
        // per-prefix slot `delta:signing_key:{prefix}`; the legacy
        // single-key slot `delta:signing_key` is empty.
        let sk_bytes = vec![7u8; 32];
        let sk = SigningKey::from_bytes(&<[u8; 32]>::try_from(sk_bytes.as_slice()).unwrap());
        let prefix = delta_core::pubkey_to_prefix(&sk.verifying_key());
        let store = store(&[(signing_key_for_prefix(&prefix).as_str(), sk_bytes.clone())]);

        // The OLD migration path probed prefix-blind (prefix = None), which
        // reads only the legacy single-key slot -> finds nothing. This is
        // exactly why the key was never migrated and SignPage later failed.
        assert_eq!(
            select_key_bytes(None, |name| store.get(name).cloned()),
            None,
            "prefix-blind probe must miss a per-prefix-only key (the bug)"
        );

        // The FIX asks by prefix (GetSigningKeyForPrefix / SignPage{prefix}),
        // which finds the key so it can be migrated forward and used to sign.
        assert_eq!(
            select_key_bytes(Some(&prefix), |name| store.get(name).cloned()),
            Some(sk_bytes),
            "prefix-aware probe must recover the per-prefix key"
        );
    }

    #[test]
    fn v6_v7_style_delegate_signs_with_per_prefix_key_only() {
        // A V6/V7 delegate holds a per-prefix key but predates
        // GetSigningKeyForPrefix, so the key can't be discovered/migrated. It
        // CAN still sign: a SignPage{prefix} loads the key via
        // `load_signing_key(Some(prefix))` == `select_key_bytes(Some(prefix))`,
        // which finds the per-prefix key even with an EMPTY legacy single slot.
        // This documents the delegate property that a future V6/V7-stranded-key
        // recovery (freenet/delta#35) would rely on. NOTE: the UI does NOT
        // currently exploit this — the SignPage-to-legacy broadcast that would
        // have was removed because it caused cross-site mis-signing; #35 tracks
        // a properly-designed replacement. Here we recover the key the way the
        // sign path does and confirm it produces a page that verifies.
        let sk = SigningKey::from_bytes(&[9u8; 32]);
        let prefix = delta_core::pubkey_to_prefix(&sk.verifying_key());
        // Only a per-prefix key is stored; the legacy single slot is empty.
        let store = store(&[(
            signing_key_for_prefix(&prefix).as_str(),
            sk.to_bytes().to_vec(),
        )]);

        // The sign path (prefix-aware) recovers the key...
        let key_bytes = select_key_bytes(Some(&prefix), |n| store.get(n).cloned())
            .expect("per-prefix key must be recoverable when signing");
        let recovered = parse_signing_key(&key_bytes).unwrap();
        let page = Page::new_with_order(1, "Home".into(), "hello".into(), 100, 0, &recovered);
        page.verify(1, &sk.verifying_key())
            .expect("page signed by the recovered per-prefix key must verify against the owner");

        // ...while prefix-BLIND discovery (what key migration uses) misses it,
        // which is precisely why the key is stranded and the sign-time
        // fallback is needed.
        assert!(select_key_bytes(None, |n| store.get(n).cloned()).is_none());
    }

    #[test]
    fn returns_none_when_nothing_stored() {
        let empty: HashMap<String, Vec<u8>> = HashMap::new();
        assert_eq!(
            select_key_bytes(Some("abcdef1234"), |name| empty.get(name).cloned()),
            None
        );
        assert_eq!(
            select_key_bytes(None, |name| empty.get(name).cloned()),
            None
        );
    }

    /// The site delegate is driven exclusively by the Delta web app via
    /// `MessageOrigin::WebApp`; inter-delegate invocation is not a supported
    /// authorization path. Regression test for the new rejection arm added
    /// alongside the freenet-stdlib 0.5.0/0.6.0 bump — `MessageOrigin::Delegate`
    /// did not exist at all before that bump, so this test pins the explicit
    /// "reject inter-delegate caller" policy so it cannot regress silently
    /// if a future refactor reorders the `match origin` arms.
    #[test]
    fn rejects_inter_delegate_origin() {
        use freenet_stdlib::prelude::{CodeHash, DelegateKey};

        // A trivial StoreKnownSites request payload so the inbound
        // message is structurally valid — the test only needs to
        // verify the origin rejection fires BEFORE request dispatch.
        let request = DelegateRequest::StoreKnownSites { sites: vec![] };
        let mut payload = Vec::new();
        into_writer(&request, &mut payload).unwrap();
        let app_msg = ApplicationMessage::new(payload);
        let inbound_msg = InboundDelegateMsg::ApplicationMessage(app_msg);

        let caller = DelegateKey::new([0xA1u8; 32], CodeHash::new([0xA2u8; 32]));
        let origin = Some(MessageOrigin::Delegate(caller));

        let result = SiteDelegate::process(
            &mut DelegateCtx::default(),
            Parameters::from(vec![]),
            origin,
            inbound_msg,
        );
        assert!(result.is_err(), "inter-delegate caller must be rejected");

        if let Err(DelegateError::Other(msg)) = result {
            assert!(
                msg.contains("does not accept inter-delegate calls"),
                "expected 'inter-delegate' rejection message, got: {msg}"
            );
        } else {
            panic!("expected DelegateError::Other, got {result:?}");
        }
    }

    // Which apps are served ---------------------------------------------------

    fn send(app: [u8; 32], payload: Vec<u8>) -> Result<Vec<OutboundDelegateMsg>, DelegateError> {
        SiteDelegate::process(
            &mut DelegateCtx::default(),
            Parameters::from(vec![]),
            Some(MessageOrigin::WebApp(ContractInstanceId::new(app))),
            InboundDelegateMsg::ApplicationMessage(ApplicationMessage::new(payload)),
        )
    }

    fn bytes(value: &impl serde::Serialize) -> Vec<u8> {
        let mut out = vec![];
        into_writer(value, &mut out).unwrap();
        out
    }

    fn address(b58: &str) -> [u8; 32] {
        let id = ContractInstanceId::try_from(b58.to_string()).unwrap();
        id.as_bytes().try_into().unwrap()
    }

    /// One of each request that the delegate understands.
    fn every_request() -> Vec<Vec<u8>> {
        let prefix = Some("abcdef1234".to_string());
        let config = delta_core::SiteConfig {
            version: 1,
            name: "name".into(),
            description: String::new(),
        };
        let requests = vec![
            DelegateRequest::StoreSigningKey {
                key_bytes: vec![1; 32],
                prefix: prefix.clone(),
            },
            DelegateRequest::SignPage {
                page_id: 1,
                title: String::new(),
                content: String::new(),
                updated_at: 1,
                order: 0,
                prefix: prefix.clone(),
            },
            DelegateRequest::SignPageDeletion {
                page_id: 1,
                deleted_at: 1,
                prefix: prefix.clone(),
            },
            DelegateRequest::SignConfig { config, prefix },
            DelegateRequest::GetPublicKey,
            DelegateRequest::GetSigningKey,
            DelegateRequest::GetSigningKeyForPrefix {
                prefix: "abcdef1234".into(),
            },
            DelegateRequest::StoreKnownSites { sites: vec![] },
            DelegateRequest::GetKnownSites,
            DelegateRequest::StoreSiteState {
                prefix: "abcdef1234".into(),
                state_bytes: vec![1],
            },
            DelegateRequest::GetSiteState {
                prefix: "abcdef1234".into(),
            },
        ];
        // A new request must be added above.
        for request in &requests {
            match request {
                DelegateRequest::StoreSigningKey { .. }
                | DelegateRequest::SignPage { .. }
                | DelegateRequest::SignPageDeletion { .. }
                | DelegateRequest::SignConfig { .. }
                | DelegateRequest::GetPublicKey
                | DelegateRequest::GetSigningKey
                | DelegateRequest::GetSigningKeyForPrefix { .. }
                | DelegateRequest::StoreKnownSites { .. }
                | DelegateRequest::GetKnownSites
                | DelegateRequest::StoreSiteState { .. }
                | DelegateRequest::GetSiteState { .. } => {}
            }
        }
        let second = [
            sign("x"),
            SiteAction::AddSiteKey(KeySource::Secret(Secret::new(&[1; 32]))),
        ]
        .map(|action| SiteRequest {
            request_id: 1,
            action,
        });
        let first = requests.iter().map(|r| bytes(r));
        first.chain(second.iter().map(|r| bytes(r))).collect()
    }

    #[test]
    fn both_addresses_of_delta_are_served() {
        for app in DELTA_APPS {
            for request in every_request() {
                assert_eq!(send(address(app), request).unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn no_other_app_is_served() {
        let mut others = vec![[0; 32], [42; 32], [255; 32]];
        for app in DELTA_APPS {
            for byte in [0, 15, 31] {
                let mut near = address(app);
                near[byte] ^= 1;
                others.push(near);
            }
        }
        for app in others {
            for request in every_request() {
                let refused = send(app, request).unwrap_err().to_string();
                assert!(refused.contains("serves only Delta"), "{refused}");
            }
        }
    }

    #[test]
    fn the_addresses_are_those_that_delta_is_published_at() {
        let published = [
            include_str!("../../../published-contract/contract-id.txt"),
            include_str!("../../../published-contract/contract-id-pq.txt"),
        ];
        assert_eq!(DELTA_APPS, published.map(str::trim));
    }

    #[test]
    fn a_failed_write_is_not_reported_as_stored() {
        let failed = stored(false, DelegateResponse::KeyStored);
        assert!(matches!(failed, DelegateResponse::Error(_)));
        let ok = stored(true, DelegateResponse::KeyStored);
        assert!(matches!(ok, DelegateResponse::KeyStored));
    }

    // Second-format sites -----------------------------------------------------

    use delta_delegate_protocol::Secret;
    use delta_site_v2::{PageBody, SiteConfig, SiteState, UnsignedPage};

    impl Secrets for HashMap<String, Vec<u8>> {
        fn read(&self, name: &str) -> Option<Vec<u8>> {
            self.get(name).cloned()
        }
        fn write(&mut self, name: &str, value: &[u8]) -> bool {
            self.insert(name.into(), value.into());
            true
        }
    }

    fn ask(
        secrets: &mut HashMap<String, Vec<u8>>,
        action: SiteAction,
    ) -> Result<SiteDelta, String> {
        let reply = answer_site_request(
            secrets,
            SiteRequest {
                request_id: 42,
                action,
            },
        );
        assert_eq!(reply.request_id, 42);
        reply.result
    }

    fn sign(site: &str) -> SiteAction {
        SiteAction::SignRecords {
            site: site.into(),
            config: Some(SiteConfig {
                version: 1,
                name: "name".into(),
                description: String::new(),
                moved_from: None,
            }),
            pages: vec![UnsignedPage {
                id: 1,
                stamp: 5,
                body: PageBody::Deleted,
            }],
        }
    }

    #[test]
    fn a_moved_site_is_signed_with_the_key_of_the_old_one() {
        let old = SigningKey::from_bytes(&[7; 32]);
        let prefix = delta_core::pubkey_to_prefix(&old.verifying_key());
        let site = SiteSigner::from_seed(&seed_from_v1(&[7; 32]))
            .unwrap()
            .site();
        // In its own slot, and in the single slot of old versions.
        for slot in [&signing_key_for_prefix(&prefix), LEGACY_SIGNING_KEY] {
            let mut secrets = store(&[(slot, vec![7; 32])]);
            let from = KeySource::OldSite {
                address: prefix.clone(),
                owner: old.verifying_key().to_bytes(),
            };
            let added = ask(&mut secrets, SiteAction::AddSiteKey(from)).unwrap();
            assert!(added.owner.is_some() && added.config.is_none());
            let signed = ask(&mut secrets, sign(&site.to_string())).unwrap();
            let state = SiteState::from_delta(&site, signed).unwrap();
            assert_eq!(state.pages.len(), 1);
        }
    }

    #[test]
    fn a_key_is_never_used_for_another_site() {
        let mut secrets = store(&[(LEGACY_SIGNING_KEY, vec![7; 32])]);
        let old = SigningKey::from_bytes(&[7; 32]).verifying_key();
        let other = SigningKey::from_bytes(&[8; 32]).verifying_key();
        for (address, owner) in [
            ("abcdef1234".into(), old),
            (delta_core::pubkey_to_prefix(&old), other),
        ] {
            let owner = owner.to_bytes();
            let source = KeySource::OldSite { address, owner };
            assert!(ask(&mut secrets, SiteAction::AddSiteKey(source)).is_err());
        }
        assert_eq!(secrets.len(), 1);

        let new = KeySource::Secret(Secret::new(&[8; 32]));
        ask(&mut secrets, SiteAction::AddSiteKey(new)).unwrap();
        let site = |b| {
            let signer = SiteSigner::from_seed(&seed_from_v1(&[b; 32])).unwrap();
            signer.site().to_string()
        };
        assert!(ask(&mut secrets, sign(&site(8))).is_ok());
        assert!(ask(&mut secrets, sign(&site(7))).is_err());
        secrets.insert(signing_key_for_prefix(&site(7)), vec![8; 32]);
        assert!(ask(&mut secrets, sign(&site(7))).is_err());
    }

    #[test]
    fn a_key_that_was_not_stored_is_an_error() {
        struct Full;
        impl Secrets for Full {
            fn read(&self, _: &str) -> Option<Vec<u8>> {
                None
            }
            fn write(&mut self, _: &str, _: &[u8]) -> bool {
                false
            }
        }
        let key = KeySource::Secret(Secret::new(&[8; 32]));
        assert!(add_site_key(&mut Full, key).is_err());
    }

    #[test]
    fn the_two_kinds_of_message_are_never_mistaken_for_each_other() {
        let new = bytes(&SiteRequest {
            request_id: 1,
            action: sign("x"),
        });
        assert!(from_reader::<DelegateRequest, _>(new.as_slice()).is_err());
        assert!(from_reader::<SiteRequest, _>(new.as_slice()).is_ok());
        let old = bytes(&DelegateRequest::GetKnownSites);
        assert!(from_reader::<SiteRequest, _>(old.as_slice()).is_err());
        let new = bytes(&SiteReply {
            request_id: 1,
            result: Err("no".into()),
        });
        assert!(from_reader::<DelegateResponse, _>(new.as_slice()).is_err());
        let old = bytes(&DelegateResponse::Error("no".into()));
        assert!(from_reader::<SiteReply, _>(old.as_slice()).is_err());
    }
}
