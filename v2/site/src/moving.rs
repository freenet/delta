//! Moving a first-format site to this format.
//!
//! The old owner key signs a pointer to the new address, and the new site names
//! the old owner key in its config. A client follows the pointer only if both
//! agree ([`moved_to`], then [`move_confirmed`]). It should then remember the
//! new address, and not follow a different pointer later without asking.
//!
//! The first contract keeps only a config and pages, so the pointer is an
//! ordinary page, under number 0, which Delta never gives to a real page.
//! Versions of Delta that predate this format show it as a page that says where
//! the site went.

use crate::owner::{seed_from_v1, SiteSigner};
use crate::state::{PageBody, SiteConfig, SiteId, SiteState, MAX_CARRIED_PAGE_ID};
use delta_core as v1;
use ed25519_dalek::SigningKey;

/// The page of a first-format site that says where it moved.
pub const POINTER_PAGE_ID: v1::PageId = 0;

const TITLE: &str = "This site has moved";
const BEFORE: &str = "This site has a new, longer address. If you still see this page, \
    reload Delta to get its latest version, then open this address:\n\n`";
const AFTER: &str = "`\n";

fn old_key(secret: &[u8; 32], old: &v1::SiteState) -> Result<SigningKey, String> {
    let key = SigningKey::from_bytes(secret);
    if key.verifying_key() != old.owner {
        return Err("this secret does not own the old site".into());
    }
    old.verify(&v1::SiteParameters::from_owner(&old.owner))?;
    Ok(key)
}

/// What [`continue_site`] makes of an old site.
pub struct ContinuedSite {
    pub signer: SiteSigner,
    pub state: SiteState,
    /// Live pages whose number is above [`MAX_CARRIED_PAGE_ID`]. They are not
    /// in `state`. Show them to the owner, who can add them as new pages; never
    /// add them unasked. Each later run lists them again.
    pub left_out: Vec<v1::PageId>,
}

/// Rebuild a first-format site at its new address, with everything signed
/// again. Every time, use the owner's own copy of the site if there is one, and
/// show the owner the result before publishing it.
///
/// The result depends only on the arguments, and page numbers, times and
/// deletions are kept. So several devices can do this at the same time, and a
/// device can do it again after a late change to the old site. Applying the
/// results to each other keeps the newest version of every carried page (a
/// deletion beats any edit), and never touches a page or config written at the
/// new address with [`SiteState::next_page_id`] and [`SiteState::next_config`].
pub fn continue_site(old_secret: &[u8; 32], old: &v1::SiteState) -> Result<ContinuedSite, String> {
    old_key(old_secret, old)?;
    let signer = SiteSigner::from_seed(&seed_from_v1(old_secret))?;
    let config = &old.config.config;
    let mut left_out = Vec::new();
    let mut state = signer.new_site(SiteConfig {
        version: config.version.into(),
        name: config.name.clone(),
        description: config.description.clone(),
        moved_from: Some(old.owner.to_bytes()),
    })?;
    for (&id, page) in &old.pages {
        if id == POINTER_PAGE_ID || old.deleted_pages.contains_key(&id) {
            continue;
        }
        if id > MAX_CARRIED_PAGE_ID {
            left_out.push(id);
            continue;
        }
        let body = PageBody::Live {
            title: page.title.clone(),
            content: page.content.clone(),
            order: page.order,
        };
        state
            .pages
            .insert(id, signer.sign_page(id, page.updated_at, body)?);
    }
    for (&id, deletion) in &old.deleted_pages {
        if id != POINTER_PAGE_ID && id <= MAX_CARRIED_PAGE_ID {
            let page = signer.sign_page(id, deletion.deleted_at, PageBody::Deleted)?;
            state.pages.insert(id, page);
        }
    }
    Ok(ContinuedSite {
        signer,
        state,
        left_out,
    })
}

/// The page to publish in the old site, as page [`POINTER_PAGE_ID`], once the
/// new site is on the network. `now` is Unix time in seconds.
///
/// Fails if the owner once deleted that page, because the first contract would
/// then ignore it.
pub fn pointer_page(
    old_secret: &[u8; 32],
    old: &v1::SiteState,
    now: u64,
) -> Result<v1::Page, String> {
    let key = old_key(old_secret, old)?;
    if old.deleted_pages.contains_key(&POINTER_PAGE_ID) {
        return Err("the old site can no longer hold a pointer to the new one".into());
    }
    let new = SiteSigner::from_seed(&seed_from_v1(old_secret))?.site();
    let after_old = old
        .pages
        .get(&POINTER_PAGE_ID)
        .map_or(0, |p| p.updated_at.saturating_add(1));
    Ok(v1::Page::new(
        POINTER_PAGE_ID,
        TITLE.into(),
        format!("{BEFORE}{new}{AFTER}"),
        now.max(after_old),
        &key,
    ))
}

/// The address that a first-format site points to. `old` must be verified.
/// Only the exact text that [`pointer_page`] writes counts. Title and
/// content are compared as one text.
pub fn moved_to(old: &v1::SiteState) -> Option<SiteId> {
    let page = old.pages.get(&POINTER_PAGE_ID)?;
    format!("{}{}", page.title, page.content)
        .strip_prefix(TITLE)?
        .strip_prefix(BEFORE)?
        .strip_suffix(AFTER)?
        .parse()
        .ok()
}

/// Whether `old` points to `new` and `new` says that it continues `old`. Both
/// must be verified.
pub fn move_confirmed(old: &v1::SiteState, new: &SiteState) -> bool {
    let address = moved_to(old);
    address.is_some()
        && address == SiteId::of(&new.owner).ok()
        && new.config.config.moved_from == Some(old.owner.to_bytes())
}
