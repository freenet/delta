//! What Delta takes from an earlier delegate: of a copy of a site, only what the
//! owner has signed.
//!
//! Edits that were not signed yet, and choices, stay behind in the earlier
//! delegate. A move that its site list records is looked up again at the old
//! site, where the owner has signed it.

use super::delegate_migration::correlation::ERR_NO_SITE_BACKUP_PREFIX;
use super::old_copies::CLEARED_GENERATIONS;
use super::second_format;
use ciborium::{de::from_reader, ser::into_writer};
use delta_core::{DelegateResponse, SiteParameters, SiteState};

/// The part of `reply` to go on with. Everything that V1 to V12 send must pass
/// through here before anything else sees it.
pub fn signed_part(generation: u32, reply: DelegateResponse) -> DelegateResponse {
    if generation >= CLEARED_GENERATIONS {
        return reply;
    }
    match reply {
        DelegateResponse::SiteState {
            prefix,
            state_bytes,
        } => match signed_copy(&prefix, &state_bytes) {
            Some(state_bytes) => DelegateResponse::SiteState {
                prefix,
                state_bytes,
            },
            // As if it had no copy.
            None => DelegateResponse::Error(format!("{ERR_NO_SITE_BACKUP_PREFIX}{prefix}")),
        },
        DelegateResponse::KnownSites(mut records) => {
            for record in &mut records {
                if second_format::recorded_move(record).is_some() {
                    record.contract_key_b58 = None;
                }
            }
            DelegateResponse::KnownSites(records)
        }
        reply => reply,
    }
}

fn signed_copy(prefix: &str, bytes: &[u8]) -> Option<Vec<u8>> {
    let mut signed = vec![];
    if let Some(site) = second_format::address(prefix) {
        let copy = second_format::signed_copy(&site, bytes)?;
        into_writer(&copy, &mut signed).ok()?;
    } else {
        let mut state: SiteState = from_reader(bytes).ok()?;
        let owner = state.owner;
        // A page that was being edited can be in a copy without a signature.
        state.pages.retain(|id, p| p.verify(*id, &owner).is_ok());
        let is_signed = |id: u64, d: &delta_core::SignedPageDeletion| {
            d.page_id == id && d.verify(&owner).is_ok()
        };
        state.deleted_pages.retain(|id, d| is_signed(*id, d));
        let prefix = prefix.to_string();
        state.verify(&SiteParameters { prefix }).ok()?;
        into_writer(&state, &mut signed).ok()?;
    }
    Some(signed)
}

#[cfg(test)]
#[path = "old_replies_tests.rs"]
mod tests;
