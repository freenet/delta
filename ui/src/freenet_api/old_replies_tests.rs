use super::super::delegate_migration::correlation::is_no_backup_error_for;
use super::*;
use ciborium::de::from_reader;
use delta_core::{
    pubkey_to_prefix, KnownSiteRecord, Page, SignedPageDeletion, SiteConfig, SiteState,
};
use ed25519_dalek::{Signature, SigningKey};

const V12: u32 = 11;

fn key(tag: u8) -> SigningKey {
    SigningKey::from_bytes(&[tag; 32])
}

/// Pages 1 and 2, and page 3 deleted.
fn copy() -> SiteState {
    let mut state = SiteState::new(SiteConfig::default(), &key(1));
    for id in [1, 2] {
        let page = Page::new(id, "Title".into(), "text".into(), 100, &key(1));
        state.pages.insert(id, page);
    }
    let deletion = SignedPageDeletion::new(3, 100, &key(1));
    state.deleted_pages.insert(3, deletion);
    state.next_page_id = 9;
    state
}

fn taken(generation: u32, prefix: &str, state_bytes: Vec<u8>) -> Option<Vec<u8>> {
    let prefix = prefix.to_string();
    let reply = DelegateResponse::SiteState {
        prefix: prefix.clone(),
        state_bytes,
    };
    match signed_part(generation, reply) {
        DelegateResponse::SiteState {
            prefix: of,
            state_bytes,
        } if of == prefix => Some(state_bytes),
        DelegateResponse::Error(e) if is_no_backup_error_for(&e, &prefix) => None,
        other => panic!("{other:?}"),
    }
}

fn take(state: &SiteState) -> Option<SiteState> {
    let mut bytes = vec![];
    into_writer(state, &mut bytes).unwrap();
    let prefix = pubkey_to_prefix(&key(1).verifying_key());
    let taken = taken(V12, &prefix, bytes)?;
    Some(from_reader(taken.as_slice()).unwrap())
}

#[test]
fn a_signed_copy_is_taken_whole() {
    assert_eq!(take(&copy()), Some(copy()));
}

#[test]
fn only_signed_pages_and_deletions_are_taken() {
    let mut state = copy();
    state.pages.get_mut(&2).unwrap().signature = Signature::from_bytes(&[0; 64]);
    let other = Page::new(4, "Title".into(), "text".into(), 100, &key(2));
    state.pages.insert(4, other);
    let other = SignedPageDeletion::new(1, 200, &key(2));
    state.deleted_pages.insert(1, other);
    // Signed, but for another page.
    let moved = state.deleted_pages[&3].clone();
    state.deleted_pages.insert(5, moved);
    let mut signed = copy();
    signed.pages.remove(&2);
    assert_eq!(take(&state), Some(signed));
}

#[test]
fn the_next_page_number_stays_near_the_signed_ones() {
    let mut state = copy();
    state.next_page_id = u64::MAX;
    assert_eq!(take(&state).unwrap().next_page_id, 1003);
}

#[test]
fn a_page_that_delta_did_not_number_is_not_taken() {
    use ed25519_dalek::Signer;
    let id = crate::state::MAX_COUNTED_PAGE_ID + 1;
    let mut page = Page::new(id, "t".into(), "c".into(), 100, &key(1));
    // Signed without its order, as Delta did at first.
    let mut signed = b"delta:page:".to_vec();
    signed.extend(id.to_le_bytes());
    signed.extend(b"tc");
    signed.extend(100u64.to_le_bytes());
    page.signature = key(1).sign(&signed);
    page.verify(id, &key(1).verifying_key()).unwrap();
    let mut state = copy();
    state.pages.insert(id, page);
    state.next_page_id = id + 1;
    let mut without = copy();
    without.next_page_id = 1003;
    assert_eq!(take(&state), Some(without));
}

#[test]
fn a_copy_without_its_owners_signature_is_not_taken() {
    let mut renamed = copy();
    renamed.config.config.name = "Other".into();
    assert_eq!(take(&renamed), None);
    assert_eq!(take(&SiteState::new(SiteConfig::default(), &key(2))), None);
    assert_eq!(taken(V12, "abc", vec![1, 2, 3]), None);
    let second = second_format::site_of_secret(&[1; 32]).unwrap().to_string();
    assert_eq!(taken(V12, &second, vec![1, 2, 3]), None);
}

#[test]
fn later_generations_are_taken_as_they_are() {
    let bytes = vec![1, 2, 3];
    assert_eq!(taken(V12 + 1, "abc", bytes.clone()), Some(bytes));
}

#[test]
fn no_contract_and_no_move_is_taken_from_a_list() {
    let new = second_format::site_of_secret(&[1; 32]).unwrap();
    let record = |prefix: &str, key: &str| KnownSiteRecord {
        prefix: prefix.into(),
        name: "Name".into(),
        is_owner: true,
        contract_key_b58: Some(key.into()),
    };
    let list = vec![
        record("a", &format!("moved:{new}")),
        record("b", "contract"),
        KnownSiteRecord::tombstone("c"),
    ];
    let DelegateResponse::KnownSites(list) = signed_part(V12, DelegateResponse::KnownSites(list))
    else {
        panic!("not a list");
    };
    assert_eq!(list.len(), 3);
    assert!(list[0].is_owner && list[0].contract_key_b58.is_none());
    assert!(list[1].is_owner && list[1].contract_key_b58.is_none());
    assert_eq!(list[1].name, "Name");
    assert!(list[2].is_tombstone());
}
