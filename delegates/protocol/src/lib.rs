//! What the UI and the site delegate say to each other about second-format
//! sites. For everything else they use `delta_core::DelegateRequest`, which
//! cannot grow: any change to `delta-core` changes the first contract's WASM.
//!
//! The key of a second-format site is the same kind of 32-byte secret as that
//! of a first-format site, and the delegate keeps it in the same way, under
//! the site's address.

use delta_site_v2::{SiteConfig, SiteDelta, UnsignedPage};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// A site owner's 32-byte secret.
#[derive(Clone, Serialize, Deserialize)]
pub struct Secret(#[serde(with = "serde_bytes")] Vec<u8>);

impl Secret {
    pub fn new(bytes: &[u8; 32]) -> Self {
        Self(bytes.to_vec())
    }

    pub fn bytes(&self) -> Result<Zeroizing<[u8; 32]>, String> {
        let bytes = self.0.as_slice().try_into();
        bytes
            .map(Zeroizing::new)
            .map_err(|_| "a site key must be 32 bytes".into())
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

impl core::fmt::Debug for Secret {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Secret(..)")
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum KeySource {
    /// A new or imported key.
    Secret(Secret),
    /// The key that the delegate holds for the first-format site at `address`.
    /// Fails if that is not the key of `owner`.
    OldSite { address: String, owner: [u8; 32] },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SiteAction {
    /// Keep this key for the second-format site it belongs to. The reply has
    /// that site's `owner` and nothing else.
    AddSiteKey(KeySource),
    /// Sign for the site at this address. The reply has the owner and the
    /// signed records. Send many pages in [`batches`].
    SignRecords {
        site: String,
        config: Option<SiteConfig>,
        pages: Vec<UnsignedPage>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteRequest {
    /// Repeated in the reply.
    pub request_id: u64,
    pub action: SiteAction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteReply {
    pub request_id: u64,
    pub result: Result<SiteDelta, String>,
}

/// A node stops a delegate call after a few seconds. Making the keys took up to
/// 0.4 s in wasmtime on a busy desktop machine, and signing a page about 8 ms.
const MAX_BATCH_PAGES: usize = 50;
const MAX_BATCH_BYTES: usize = 256 * 1024;

/// Split pages into parts that the delegate can sign in one call each. A page
/// that is larger than the limit gets a part of its own.
pub fn batches(pages: Vec<UnsignedPage>) -> Vec<Vec<UnsignedPage>> {
    let mut out: Vec<Vec<UnsignedPage>> = Vec::new();
    let mut bytes = 0;
    for page in pages {
        let size = page.size();
        match out.last_mut() {
            Some(part) if part.len() < MAX_BATCH_PAGES && bytes + size <= MAX_BATCH_BYTES => {
                bytes += size;
                part.push(page);
            }
            _ => {
                bytes = size;
                out.push(vec![page]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use delta_site_v2::PageBody;

    fn page(id: u64, len: usize) -> UnsignedPage {
        UnsignedPage {
            id,
            stamp: 1,
            body: PageBody::Live {
                title: String::new(),
                content: "x".repeat(len),
                order: 0,
            },
        }
    }

    #[test]
    fn batches_keep_every_page_in_order_and_stay_within_the_limits() {
        let mut pages: Vec<_> = (1..=120).map(|id| page(id, 10)).collect();
        pages.push(page(121, MAX_BATCH_BYTES + 1));
        pages.extend((122..=125).map(|id| page(id, MAX_BATCH_BYTES / 2)));
        let parts = batches(pages.clone());
        assert_eq!(
            parts.iter().map(Vec::len).collect::<Vec<_>>(),
            [50, 50, 20, 1, 2, 2]
        );
        assert_eq!(parts.concat(), pages);
        assert!(batches(vec![]).is_empty());
    }
}
