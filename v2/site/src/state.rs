use core::fmt;
use core::str::FromStr;
use freenet_crypto::{key_set_id, AlgId, SignatureSet, VerifyingKeySet, HYBRID_DEFAULT};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Stable page number, never reused.
pub type PageId = u64;

/// Highest page number. Every page and every deleted page costs a signature
/// check, and a node stops a contract call after 5 seconds. Checking this many
/// took 1.6 s in wasmtime on a busy desktop machine. Limiting the number,
/// rather than counting pages, means that merging two valid states can never
/// produce one that is over the limit. As numbers are never reused, this is
/// also how many pages a site can have in its lifetime.
pub const MAX_PAGE_ID: PageId = 1000;

/// In a site that moved here from the first format, the pages that came along
/// have numbers up to this one, and new pages have higher numbers. A page
/// created late at the old address can then never meet an unrelated new one.
pub const MAX_CARRIED_PAGE_ID: PageId = 500;

/// The lowest config version written at the new address of a site that moved.
/// First-format versions are `u32`, so all of them are lower.
const FIRST_MOVED_VERSION: u64 = 1 << 32;

/// Length of a [`SiteId`] in bytes.
pub const SITE_ID_LEN: usize = 24;

/// The keys in an owner's key set, all of which the address commits to.
///
/// SLH-DSA signs nothing yet. It is there because an address can never gain a
/// key later: it lets a future contract accept replacement keys that a forger
/// of the other two could not have signed.
pub const KEY_SET_ALGS: &[AlgId] = &[AlgId::ED25519, AlgId::ML_DSA_65, AlgId::SLH_DSA_SHA2_128S];

/// The algorithms that must sign every record.
pub const REQUIRED_ALGS: &[AlgId] = HYBRID_DEFAULT;

const KEY_SET_DOMAIN: &[u8] = b"freenet-delta site v2";
const CONFIG_DOMAIN: &[u8] = b"freenet-delta site-config v2";
const PAGE_DOMAIN: &[u8] = b"freenet-delta site-page v2";
const DIGEST_CONTEXT: &str = "freenet-delta v2 2027-01 record digest";

/// A site's address: the first 24 bytes of the hash of its owner's key set.
/// Written in base58, usually as 33 characters.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SiteId([u8; SITE_ID_LEN]);

impl SiteId {
    /// The address of the site owned by `keys`.
    pub fn of(keys: &VerifyingKeySet) -> Result<Self, String> {
        if !keys
            .keys()
            .iter()
            .map(|k| k.alg())
            .eq(KEY_SET_ALGS.iter().copied())
        {
            return Err("the owner's key set does not have exactly the expected keys".into());
        }
        let full = key_set_id(KEY_SET_DOMAIN, keys).map_err(|e| e.to_string())?;
        let mut id = [0; SITE_ID_LEN];
        id.copy_from_slice(&full[..SITE_ID_LEN]);
        Ok(Self(id))
    }

    /// Read the contract parameters, which are the bare 24 bytes.
    pub fn from_params(params: &[u8]) -> Result<Self, String> {
        params.try_into().map(Self).map_err(|_| {
            format!(
                "expected {SITE_ID_LEN} parameter bytes, got {}",
                params.len()
            )
        })
    }

    /// The contract parameters.
    pub fn as_bytes(&self) -> &[u8; SITE_ID_LEN] {
        &self.0
    }
}

impl fmt::Display for SiteId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&bs58::encode(self.0).into_string())
    }
}

impl fmt::Debug for SiteId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SiteId({self})")
    }
}

impl FromStr for SiteId {
    type Err = String;

    /// Accepts only base58 of exactly 24 bytes, so a first-format address (10
    /// characters) is never mistaken for one of these.
    fn from_str(s: &str) -> Result<Self, String> {
        let mut id = [0; SITE_ID_LEN];
        match bs58::decode(s).onto(&mut id) {
            Ok(SITE_ID_LEN) => Ok(Self(id)),
            _ => Err("not a Delta site address".into()),
        }
    }
}

/// Where a record stands among all records for the same slot. The highest one
/// wins. A deletion beats every live page, because page numbers are never
/// reused. The digest covers the signatures too, so two different records
/// never compare equal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Rank {
    pub deleted: bool,
    pub stamp: u64,
    #[serde(with = "serde_bytes")]
    pub digest: [u8; 32],
}

impl Rank {
    fn new(deleted: bool, stamp: u64, payload: &[u8], sigs: &SignatureSet) -> Self {
        let mut h = blake3::Hasher::new_derive_key(DIGEST_CONTEXT);
        h.update(&(payload.len() as u64).to_be_bytes());
        h.update(payload);
        h.update(&sigs.to_bytes());
        Self {
            deleted,
            stamp,
            digest: *h.finalize().as_bytes(),
        }
    }
}

/// Append a string with its length, so that no two field lists encode alike.
fn put_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u64).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteConfig {
    /// Must increase with every change.
    pub version: u64,
    pub name: String,
    pub description: String,
    /// The Ed25519 owner key of the first-format site that this one continues.
    /// Anyone can claim any key here, so it means nothing until that key's
    /// owner names this site too: see `move_confirmed`.
    #[serde(with = "serde_bytes")]
    pub moved_from: Option<[u8; 32]>,
}

impl SiteConfig {
    fn payload(&self, site: &SiteId) -> Vec<u8> {
        let mut p = site.0.to_vec();
        p.extend_from_slice(&self.version.to_be_bytes());
        put_str(&mut p, &self.name);
        put_str(&mut p, &self.description);
        match &self.moved_from {
            None => p.push(0),
            Some(key) => {
                p.push(1);
                p.extend_from_slice(key);
            }
        }
        p
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigRecord {
    pub config: SiteConfig,
    pub sigs: SignatureSet,
}

impl ConfigRecord {
    fn verify(&self, site: &SiteId, owner: &VerifyingKeySet) -> Result<(), String> {
        owner
            .verify_exact(
                REQUIRED_ALGS,
                CONFIG_DOMAIN,
                &self.config.payload(site),
                &self.sigs,
            )
            .map_err(|e| format!("site config: {e}"))
    }

    fn rank(&self, site: &SiteId) -> Rank {
        Rank::new(
            false,
            self.config.version,
            &self.config.payload(site),
            &self.sigs,
        )
    }

    #[cfg(feature = "client")]
    pub(crate) fn sign(
        config: SiteConfig,
        site: &SiteId,
        keys: &freenet_crypto::SigningKeySet,
    ) -> Result<Self, String> {
        let sigs = keys
            .sign(CONFIG_DOMAIN, &config.payload(site))
            .map_err(|e| e.to_string())?;
        Ok(Self { config, sigs })
    }
}

/// What a page slot holds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum PageBody {
    Live {
        title: String,
        /// Markdown. Links to other pages use `[[page_id|text]]`.
        content: String,
        /// Sidebar position, lowest first.
        order: u32,
    },
    /// The page is gone for good.
    Deleted,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageRecord {
    /// Unix time in seconds of the edit or deletion. An edit must use a higher
    /// value than the page it replaces, even within the same second.
    pub stamp: u64,
    pub body: PageBody,
    pub sigs: SignatureSet,
}

fn page_payload(site: &SiteId, page: PageId, stamp: u64, body: &PageBody) -> Vec<u8> {
    let mut p = site.0.to_vec();
    p.extend_from_slice(&page.to_be_bytes());
    p.extend_from_slice(&stamp.to_be_bytes());
    match body {
        PageBody::Live {
            title,
            content,
            order,
        } => {
            p.push(1);
            p.extend_from_slice(&order.to_be_bytes());
            put_str(&mut p, title);
            put_str(&mut p, content);
        }
        PageBody::Deleted => p.push(0),
    }
    p
}

fn check_page_id(page: PageId) -> Result<(), String> {
    if (1..=MAX_PAGE_ID).contains(&page) {
        Ok(())
    } else {
        Err(format!("page number {page} is not in 1..={MAX_PAGE_ID}"))
    }
}

impl PageRecord {
    fn verify(&self, site: &SiteId, page: PageId, owner: &VerifyingKeySet) -> Result<(), String> {
        check_page_id(page)?;
        let payload = page_payload(site, page, self.stamp, &self.body);
        owner
            .verify_exact(REQUIRED_ALGS, PAGE_DOMAIN, &payload, &self.sigs)
            .map_err(|e| format!("page {page}: {e}"))
    }

    fn rank(&self, site: &SiteId, page: PageId) -> Rank {
        Rank::new(
            matches!(self.body, PageBody::Deleted),
            self.stamp,
            &page_payload(site, page, self.stamp, &self.body),
            &self.sigs,
        )
    }

    #[cfg(feature = "client")]
    pub(crate) fn sign(
        site: &SiteId,
        page: PageId,
        stamp: u64,
        body: PageBody,
        keys: &freenet_crypto::SigningKeySet,
    ) -> Result<Self, String> {
        check_page_id(page)?;
        let sigs = keys
            .sign(PAGE_DOMAIN, &page_payload(site, page, stamp, &body))
            .map_err(|e| e.to_string())?;
        Ok(Self { stamp, body, sigs })
    }
}

/// The whole site, as the contract stores it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteState {
    pub owner: VerifyingKeySet,
    pub config: ConfigRecord,
    pub pages: BTreeMap<PageId, PageRecord>,
}

/// Part of a site: whatever the receiver lacks.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteDelta {
    /// Needed only by a receiver that has nothing yet.
    pub owner: Option<VerifyingKeySet>,
    pub config: Option<ConfigRecord>,
    pub pages: BTreeMap<PageId, PageRecord>,
}

/// Which record a peer holds in each slot.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteSummary {
    pub config: Option<Rank>,
    pub pages: BTreeMap<PageId, Rank>,
}

impl From<SiteState> for SiteDelta {
    fn from(s: SiteState) -> Self {
        Self {
            owner: Some(s.owner),
            config: Some(s.config),
            pages: s.pages,
        }
    }
}

impl SiteDelta {
    pub fn is_empty(&self) -> bool {
        self.owner.is_none() && self.config.is_none() && self.pages.is_empty()
    }
}

fn check_owner(site: &SiteId, owner: &VerifyingKeySet) -> Result<(), String> {
    if SiteId::of(owner)? == *site {
        Ok(())
    } else {
        Err("the owner's keys do not belong to this address".into())
    }
}

impl SiteState {
    /// Check everything against the address.
    pub fn verify(&self, site: &SiteId) -> Result<(), String> {
        check_owner(site, &self.owner)?;
        self.config.verify(site, &self.owner)?;
        for (&id, page) in &self.pages {
            page.verify(site, id, &self.owner)?;
        }
        Ok(())
    }

    /// Start a site from a delta that has at least the keys and the config.
    pub fn from_delta(site: &SiteId, delta: SiteDelta) -> Result<Self, String> {
        let (Some(owner), Some(config)) = (delta.owner, delta.config) else {
            return Err("a new site needs its owner's keys and its config".into());
        };
        let state = Self {
            owner,
            config,
            pages: delta.pages,
        };
        state.verify(site)?;
        Ok(state)
    }

    /// Take every record that ranks above the one held. `self` must already be
    /// valid. Records that lose are ignored without checking their signatures.
    /// On an error `self` is unchanged.
    pub fn apply(&mut self, site: &SiteId, delta: SiteDelta) -> Result<(), String> {
        if delta.owner.is_some_and(|o| o != self.owner) {
            return Err("the update is from a different owner".into());
        }
        let config = delta
            .config
            .filter(|c| c.rank(site) > self.config.rank(site));
        if let Some(c) = &config {
            c.verify(site, &self.owner)?;
        }
        let mut pages = delta.pages;
        pages.retain(|&id, new| {
            self.pages
                .get(&id)
                .is_none_or(|old| new.rank(site, id) > old.rank(site, id))
        });
        for (&id, page) in &pages {
            page.verify(site, id, &self.owner)?;
        }
        if let Some(c) = config {
            self.config = c;
        }
        self.pages.extend(pages);
        Ok(())
    }

    /// The number for a new page, or `None` if the site has used them all.
    pub fn next_page_id(&self) -> Option<PageId> {
        let used = self.pages.keys().next_back().copied().unwrap_or(0);
        let next = match self.config.config.moved_from {
            Some(_) => used.max(MAX_CARRIED_PAGE_ID) + 1,
            None => used + 1,
        };
        (next <= MAX_PAGE_ID).then_some(next)
    }

    /// The config to sign when the owner changes the name or description.
    pub fn next_config(&self, name: String, description: String) -> SiteConfig {
        let old = &self.config.config;
        let next = old.version.saturating_add(1);
        SiteConfig {
            version: match old.moved_from {
                Some(_) => next.max(FIRST_MOVED_VERSION),
                None => next,
            },
            name,
            description,
            moved_from: old.moved_from,
        }
    }

    pub fn summarize(&self, site: &SiteId) -> SiteSummary {
        SiteSummary {
            config: Some(self.config.rank(site)),
            pages: self
                .pages
                .iter()
                .map(|(&id, p)| (id, p.rank(site, id)))
                .collect(),
        }
    }

    /// Everything that ranks above what the peer holds.
    pub fn delta_for(&self, site: &SiteId, peer: &SiteSummary) -> SiteDelta {
        SiteDelta {
            owner: peer.config.is_none().then(|| self.owner.clone()),
            config: (Some(self.config.rank(site)) > peer.config).then(|| self.config.clone()),
            pages: self
                .pages
                .iter()
                .filter(|(id, p)| Some(p.rank(site, **id)) > peer.pages.get(id).copied())
                .map(|(&id, p)| (id, p.clone()))
                .collect(),
        }
    }
}
