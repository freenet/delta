//! Clears the signing keys and the site list out of earlier delegates, once
//! the current one has them, so that a site's key is kept in one place.
//!
//! Earlier delegates have no request to delete anything, but storing replaces
//! what was there. A key is replaced by [`BLANK_KEY`], and the site list by an
//! empty one. **This cannot be undone**, so nothing is cleared before the
//! current delegate has handed out the same key itself, or, where the earlier
//! one cannot hand out its key, the key of the same site. And nothing is
//! remembered between page loads: each looks at what is there, so one that is
//! cut short at any point is finished by the next.
//!
//! The replies carry no request id. They are matched by their order, which a
//! lost reply can upset for a while (see `correlation`). So what is cleared
//! never depends on which request a reply belongs to, only on what it holds and
//! on which delegate sent it.

use super::delegate_migration::{
    correlation, is_no_usable_signing_key, signing_key_site, DeltaDelegateChannel,
    PredecessorCapabilities,
};
use delta_core::{pubkey_to_prefix, DelegateRequest, DelegateResponse, KnownSiteRecord};
use ed25519_dalek::{SigningKey, VerifyingKey};
use freenet_migrate::DelegateLineageEntry;
use freenet_stdlib::prelude::{CodeHash, DelegateKey};
use std::collections::BTreeSet;

/// What a cleared slot holds. It is no site's key.
pub const BLANK_KEY: [u8; 32] = [0; 32];

/// V1 to V12 are cleared. Later generations know Delta's addresses and keep
/// what they hold.
pub const CLEARED_GENERATIONS: u32 = 12;

/// The first generation (V6) with a key slot for each site. Those before it
/// ignore the site in `StoreSigningKey` and have a single slot.
const FIRST_WITH_SITE_SLOTS: u32 = 5;

pub fn is_blank(key: &VerifyingKey) -> bool {
    *key == SigningKey::from_bytes(&BLANK_KEY).verifying_key()
}

/// Clear the generations in `earlier`, or `only` one of them, and say what could
/// not be cleared. `earlier` are those that are known to be on this node, and
/// `sites` the addresses that this page knows, removed ones included.
pub async fn clear_old_copies<C: DeltaDelegateChannel>(
    channel: &C,
    current: &DelegateKey,
    earlier: &[DelegateLineageEntry],
    only: Option<u32>,
    sites: &[String],
) -> Vec<String> {
    let clearing = |entry: &DelegateLineageEntry| Clearing {
        channel,
        current,
        old: DelegateKey::new(entry.delegate_key, CodeHash::new(entry.code_hash)),
        generation: entry.generation,
        left: Vec::new(),
    };
    let cleared = |e: &&DelegateLineageEntry| e.generation < CLEARED_GENERATIONS;
    let mut left = Vec::new();
    // The newest first, as in the walk.
    for entry in earlier.iter().rev().filter(cleared) {
        if only.is_some_and(|only| only != entry.generation) {
            continue;
        }
        let later = earlier.iter().filter(cleared);
        let later = later.filter(|e| e.generation > entry.generation);
        let mut this = clearing(entry);
        if let Err(e) = this.run(sites, later.map(clearing).collect()).await {
            this.left.push(e);
        }
        let name = format!("V{}", entry.generation + 1);
        left.extend(this.left.iter().map(|what| format!("{name}: {what}")));
    }
    left
}

struct Clearing<'a, C> {
    channel: &'a C,
    current: &'a DelegateKey,
    old: DelegateKey,
    generation: u32,
    /// What stays, and why. A failed request ends the run as an `Err` instead.
    left: Vec<String>,
}

impl<C: DeltaDelegateChannel> Clearing<'_, C> {
    async fn run(&mut self, sites: &[String], later: Vec<Self>) -> Result<(), String> {
        let can = PredecessorCapabilities::of_generation(self.generation);
        let listed = if can.known_sites {
            self.list(&self.old).await?
        } else {
            Vec::new()
        };
        // Each later generation once took over the keys of this one, but not
        // always the sites. So its slots are cleared before anything that names
        // them is.
        let mut later = later;
        let mut named = BTreeSet::new();
        if let Some(owner) = self.single_slot_owner().await? {
            named.insert(pubkey_to_prefix(&owner));
            self.clear_later_slots(&mut later, &named).await?;
            if self.left.is_empty() {
                self.clear_single_slot(can, owner).await?;
            }
        }
        named.extend(listed.iter().map(|r| r.prefix.clone()));
        self.clear_later_slots(&mut later, &named).await?;
        named.extend(sites.iter().cloned());
        let stored = self.list(self.current).await?;
        named.extend(stored.into_iter().map(|r| r.prefix));
        self.clear_slots(&named, &listed).await?;
        // Last, because it says which slots there are.
        if self.left.is_empty() && !listed.is_empty() {
            self.clear_list(&listed).await?;
        }
        Ok(())
    }

    async fn clear_later_slots(
        &mut self,
        later: &mut [Self],
        sites: &BTreeSet<String>,
    ) -> Result<(), String> {
        for later in later {
            later.clear_slots(sites, &[]).await?;
            self.left.append(&mut later.left);
        }
        Ok(())
    }

    async fn clear_slots(
        &mut self,
        sites: &BTreeSet<String>,
        listed: &[KnownSiteRecord],
    ) -> Result<(), String> {
        if self.generation < FIRST_WITH_SITE_SLOTS {
            return Ok(());
        }
        let can = PredecessorCapabilities::of_generation(self.generation);
        for site in sites {
            if can.per_prefix_key {
                self.clear_site_slot(site).await?;
            } else {
                self.clear_unreadable_slot(site, listed).await?;
            }
        }
        Ok(())
    }

    /// The slot without a site. `GetPublicKey` reads no other, so its answer
    /// says for certain whose key is in there.
    async fn clear_single_slot(
        &mut self,
        can: PredecessorCapabilities,
        owner: VerifyingKey,
    ) -> Result<(), String> {
        let site = pubkey_to_prefix(&owner);
        // V1 to V3 cannot hand out the key, but the current delegate may have
        // got it from a later generation or from an import.
        let key = if can.signing_key {
            self.key(&self.old, DelegateRequest::GetSigningKey).await?
        } else {
            self.site_key(self.current, &site).await?
        };
        let key = key.filter(|k| SigningKey::from_bytes(k).verifying_key() == owner);
        let Some(key) = key else {
            self.left.push(format!("could not read the key of {site}"));
            return Ok(());
        };
        if self.current_has(&site, &key).await? {
            self.store_blank(None).await?;
            if self.single_slot_owner().await?.is_some() {
                self.left.push(format!("the key of {site} is still there"));
            }
        }
        Ok(())
    }

    async fn clear_site_slot(&mut self, site: &str) -> Result<(), String> {
        let Some(key) = self.site_key(&self.old, site).await? else {
            return Ok(());
        };
        // Another site's key does not say for certain what this slot holds.
        let found = signing_key_site(&key, site).unwrap_or_default();
        if found != site && !self.current_has_key_of(site).await? {
            self.left
                .push(format!("got another key than that of {site}"));
            return Ok(());
        }
        if self.current_has(&found, &key).await? {
            self.store_blank(Some(site)).await?;
            if self.site_key(&self.old, site).await?.is_some() {
                self.left.push(format!("the key of {site} is still there"));
            }
        }
        Ok(())
    }

    /// V6 and V7 can sign with the key of a site, but not hand it out. So here
    /// it is enough that the current delegate hands out the key of this site.
    async fn clear_unreadable_slot(
        &mut self,
        site: &str,
        listed: &[KnownSiteRecord],
    ) -> Result<(), String> {
        let had_key = |r: &KnownSiteRecord| r.prefix == site && (r.is_owner || r.is_tombstone());
        if self.current_has_key_of(site).await? {
            self.store_blank(Some(site)).await?;
        } else if listed.iter().any(had_key) {
            self.left.push(format!("may have a key of {site}"));
        }
        Ok(())
    }

    async fn clear_list(&mut self, listed: &[KnownSiteRecord]) -> Result<(), String> {
        let stored = self.list(self.current).await?;
        // A tab with an earlier Delta may have changed it since `listed`.
        let again = self.list(&self.old).await?;
        let only_here = |old: &&KnownSiteRecord| {
            let what = |r: &KnownSiteRecord| (r.prefix.clone(), r.is_owner, r.is_tombstone());
            let has = |r: &KnownSiteRecord| {
                r.prefix == old.prefix && (r.is_owner || r.is_tombstone() || !old.is_owner)
            };
            !stored.iter().any(has) || !listed.iter().any(|r| what(r) == what(old))
        };
        if let Some(record) = again.iter().find(only_here) {
            let site = &record.prefix;
            self.left.push(format!("only its list has {site}"));
            return Ok(());
        }
        let request = DelegateRequest::StoreKnownSites { sites: Vec::new() };
        match self.ask(&self.old, request).await? {
            DelegateResponse::SitesStored => Ok(()),
            _ => Err("the site list was not replaced".into()),
        }
    }

    async fn current_has_key_of(&self, site: &str) -> Result<bool, String> {
        let held = self.site_key(self.current, site).await?;
        Ok(held.is_some_and(|k| signing_key_site(&k, site).as_deref() == Some(site)))
    }

    /// Give the current delegate this key of `site`, unless it has another one,
    /// and say whether it hands it out again. It gets the key even if it seems
    /// to have it, because a site that moved has the same key at both addresses,
    /// and the reply does not say which of them it is about.
    async fn current_has(&mut self, site: &str, key: &[u8; 32]) -> Result<bool, String> {
        let held = self.site_key(self.current, site).await?;
        // It answers with the key in its single slot if it has none for `site`.
        let has_another =
            held.is_some_and(|k| k != *key && signing_key_site(&k, site).as_deref() == Some(site));
        let mut same = false;
        if !has_another {
            let request = DelegateRequest::StoreSigningKey {
                key_bytes: key.to_vec(),
                prefix: Some(site.into()),
            };
            let stored = self.ask(self.current, request).await?;
            let held = self.site_key(self.current, site).await?;
            same = matches!(stored, DelegateResponse::KeyStored) && held.as_ref() == Some(key);
        }
        if !same {
            let what = format!("the current delegate does not have this key of {site}");
            self.left.push(what);
        }
        Ok(same)
    }

    async fn store_blank(&self, site: Option<&str>) -> Result<(), String> {
        let request = DelegateRequest::StoreSigningKey {
            key_bytes: BLANK_KEY.to_vec(),
            prefix: site.map(Into::into),
        };
        match self.ask(&self.old, request).await? {
            DelegateResponse::KeyStored => Ok(()),
            _ => Err("a key was not replaced".into()),
        }
    }

    async fn single_slot_owner(&self) -> Result<Option<VerifyingKey>, String> {
        match self.ask(&self.old, DelegateRequest::GetPublicKey).await? {
            DelegateResponse::PublicKey(owner) => Ok(Some(owner).filter(|o| !is_blank(o))),
            DelegateResponse::Error(e) if is_no_usable_signing_key(&e) => Ok(None),
            _ => Err("no answer about its key".into()),
        }
    }

    async fn site_key(&self, of: &DelegateKey, site: &str) -> Result<Option<[u8; 32]>, String> {
        let prefix = site.to_string();
        self.key(of, DelegateRequest::GetSigningKeyForPrefix { prefix })
            .await
    }

    async fn key(
        &self,
        of: &DelegateKey,
        request: DelegateRequest,
    ) -> Result<Option<[u8; 32]>, String> {
        match self.ask(of, request).await? {
            DelegateResponse::SigningKey(key) => {
                Ok(key.try_into().ok().filter(|k| *k != BLANK_KEY))
            }
            DelegateResponse::Error(e) if is_no_usable_signing_key(&e) => Ok(None),
            _ => Err("no answer about a key".into()),
        }
    }

    async fn list(&self, of: &DelegateKey) -> Result<Vec<KnownSiteRecord>, String> {
        match self.ask(of, DelegateRequest::GetKnownSites).await? {
            DelegateResponse::KnownSites(records) => Ok(records),
            // Nobody can read such a list, and it does not get better.
            DelegateResponse::Error(e)
                if *of == self.old && e.starts_with(correlation::ERR_KNOWN_SITES_DECODE_PREFIX) =>
            {
                Ok(Vec::new())
            }
            _ => Err("no answer about the site list".into()),
        }
    }

    async fn ask(
        &self,
        target: &DelegateKey,
        request: DelegateRequest,
    ) -> Result<DelegateResponse, String> {
        let reply = self.channel.request(target, request).await;
        reply
            .map_err(|e| format!("{e:?}"))?
            .ok_or_else(|| "no reply".into())
    }
}

#[cfg(test)]
#[path = "old_copies_tests.rs"]
mod tests;
