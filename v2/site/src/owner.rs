use crate::state::*;
use freenet_crypto::{SigningKeySet, VerifyingKeySet};
use zeroize::Zeroizing;

const SEED_CONTEXT: &str = "freenet-delta v2 2027-01 site seed from v1 signing key";

/// The seed of the site that continues a first-format site, from the 32-byte
/// Ed25519 secret of the old one. Every device that holds the old secret gets
/// the same new address. Someone who recovers the Ed25519 private scalar from
/// the public key still does not have this secret, because the scalar is a hash
/// of it.
pub fn seed_from_v1(ed25519_secret: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(blake3::derive_key(SEED_CONTEXT, ed25519_secret))
}

/// Signs for one site.
pub struct SiteSigner {
    site: SiteId,
    owner: VerifyingKeySet,
    keys: SigningKeySet,
}

impl SiteSigner {
    pub fn from_seed(seed: &[u8; 32]) -> Result<Self, String> {
        let owner = SigningKeySet::from_seed(seed, KEY_SET_ALGS)
            .map_err(|e| e.to_string())?
            .verifying_keys();
        Ok(Self {
            site: SiteId::of(&owner)?,
            owner,
            keys: SigningKeySet::from_seed(seed, REQUIRED_ALGS).map_err(|e| e.to_string())?,
        })
    }

    pub fn site(&self) -> SiteId {
        self.site
    }

    pub fn owner(&self) -> &VerifyingKeySet {
        &self.owner
    }

    /// A site without pages.
    pub fn new_site(&self, config: SiteConfig) -> Result<SiteState, String> {
        Ok(SiteState {
            owner: self.owner.clone(),
            config: self.sign_config(config)?,
            pages: Default::default(),
        })
    }

    pub fn sign_config(&self, config: SiteConfig) -> Result<ConfigRecord, String> {
        ConfigRecord::sign(config, &self.site, &self.keys)
    }

    pub fn sign_page(
        &self,
        page: PageId,
        stamp: u64,
        body: PageBody,
    ) -> Result<PageRecord, String> {
        PageRecord::sign(&self.site, page, stamp, body, &self.keys)
    }
}
