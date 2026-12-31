//! Delta's second site format ("v2").
//!
//! It differs from the first format (`delta-core`) in three ways:
//!
//! - **Address.** A [`SiteId`] is 24 bytes of a hash over the owner's whole
//!   key set, 33 base58 characters in a link. It is the contract's only
//!   parameter. The keys themselves are in the state, and the contract checks
//!   them against the address.
//! - **Signatures.** Everything is signed with Ed25519 and ML-DSA-65, and both
//!   must verify ([`REQUIRED_ALGS`]).
//! - **Merging.** The config and each page are one signed record with a total
//!   order ([`Rank`]), and merging keeps the higher record. So the result does
//!   not depend on the order in which updates arrive, whatever the owner signed.
//!
//! This is a separate crate because any change to `delta-core` changes the
//! first contract's WASM, and with it the address of every existing site.
//!
//! With the `client` feature, a first-format site moves here with
//! `continue_site` and `pointer_page`.

#[cfg(feature = "client")]
mod moving;
#[cfg(feature = "client")]
mod owner;
mod state;

#[cfg(feature = "client")]
pub use moving::{
    continue_site, move_confirmed, moved_to, plan_move, pointer_page, pointer_text, ContinuedSite,
    MovePlan, UnsignedPage, POINTER_PAGE_ID,
};
#[cfg(feature = "client")]
pub use owner::{seed_from_v1, SiteSigner};
pub use state::{
    ConfigRecord, PageBody, PageId, PageRecord, Rank, SiteConfig, SiteDelta, SiteId, SiteState,
    SiteSummary, KEY_SET_ALGS, MAX_CARRIED_PAGE_ID, MAX_PAGE_ID, REQUIRED_ALGS, SITE_ID_LEN,
};
