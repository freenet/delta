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
use crate::state::{PageBody, PageId, SiteConfig, SiteId, SiteState, MAX_CARRIED_PAGE_ID};
use delta_core as v1;
use ed25519_dalek::SigningKey;
use serde::{Deserialize, Serialize};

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

/// A page or a deletion that still has to be signed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsignedPage {
    pub id: PageId,
    pub stamp: u64,
    pub body: PageBody,
}

impl UnsignedPage {
    /// Bytes of text in the page.
    pub fn size(&self) -> usize {
        match &self.body {
            PageBody::Live { title, content, .. } => title.len() + content.len(),
            PageBody::Deleted => 0,
        }
    }
}

/// What [`continue_site`] signs, for a caller that has to sign it in parts.
pub struct MovePlan {
    pub config: SiteConfig,
    pub pages: Vec<UnsignedPage>,
    /// See [`ContinuedSite::left_out`].
    pub left_out: Vec<v1::PageId>,
}

/// The unsigned content of the site that continues `old`. All that
/// [`continue_site`] says about its result holds for this too.
pub fn plan_move(old: &v1::SiteState) -> Result<MovePlan, String> {
    old.verify(&v1::SiteParameters::from_owner(&old.owner))?;
    let config = &old.config.config;
    let mut plan = MovePlan {
        config: SiteConfig {
            version: config.version.into(),
            name: config.name.clone(),
            description: config.description.clone(),
            moved_from: Some(old.owner.to_bytes()),
        },
        pages: Vec::new(),
        left_out: Vec::new(),
    };
    for (&id, page) in &old.pages {
        if id == POINTER_PAGE_ID || old.deleted_pages.contains_key(&id) {
            continue;
        }
        if id > MAX_CARRIED_PAGE_ID {
            plan.left_out.push(id);
            continue;
        }
        plan.pages.push(UnsignedPage {
            id,
            stamp: page.updated_at,
            body: PageBody::Live {
                title: page.title.clone(),
                content: page.content.clone(),
                order: page.order,
            },
        });
    }
    for (&id, deletion) in &old.deleted_pages {
        if id != POINTER_PAGE_ID && id <= MAX_CARRIED_PAGE_ID {
            plan.pages.push(UnsignedPage {
                id,
                stamp: deletion.deleted_at,
                body: PageBody::Deleted,
            });
        }
    }
    Ok(plan)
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
    let plan = plan_move(old)?;
    let mut state = signer.new_site(plan.config)?;
    for page in plan.pages {
        let record = signer.sign_page(page.id, page.stamp, page.body)?;
        state.pages.insert(page.id, record);
    }
    Ok(ContinuedSite {
        signer,
        state,
        left_out: plan.left_out,
    })
}

/// Title and content of the page that points to `new`.
pub fn pointer_text(new: &SiteId) -> (String, String) {
    (TITLE.into(), format!("{BEFORE}{new}{AFTER}"))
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
    let (title, content) = pointer_text(&new);
    Ok(v1::Page::new(
        POINTER_PAGE_ID,
        title,
        content,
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
