//! The delegate and the network are played by [`play_delegate`] and
//! [`fake_node`], with one browser tab per [`in_tab`].

use super::super::moving::{self, *};
use super::*;
use delta_core::{DelegateRequest, DelegateResponse, KnownSiteRecord};
use delta_site_v2::{seed_from_v1, SiteSigner};
use ed25519_dalek::SigningKey;
use freenet_stdlib::prelude::{
    ApplicationMessage, Delegate, DelegateCode, DelegateKey, OutboundDelegateMsg, WrappedState,
};
use std::cell::{Cell, RefCell};

thread_local! {
    /// The delegate's storage: keys by address, copies of sites, the site list.
    static KEYS: RefCell<BTreeMap<String, [u8; 32]>> = const { RefCell::new(BTreeMap::new()) };
    static BACKUPS: RefCell<BTreeMap<String, Vec<u8>>> = const { RefCell::new(BTreeMap::new()) };
    static LIST: RefCell<Vec<KnownSiteRecord>> = const { RefCell::new(Vec::new()) };
    /// Second-format sites on the network.
    static NET: RefCell<BTreeMap<SiteId, SiteState>> = const { RefCell::new(BTreeMap::new()) };
    static PUTS_FAIL: Cell<bool> = const { Cell::new(false) };
    /// The delegate does not get the copies that it is sent.
    static BACKUPS_FAIL: Cell<bool> = const { Cell::new(false) };
    static SIGNED: Cell<usize> = const { Cell::new(0) };
}

pub mod fake_node {
    use super::*;
    use delta_delegate_protocol::SiteReply;

    pub async fn ask(action: SiteAction) -> Result<SiteDelta, String> {
        let signer = |secret: &[u8; 32]| SiteSigner::from_seed(&seed_from_v1(secret));
        match action {
            SiteAction::AddSiteKey(source) => {
                let secret = match source {
                    KeySource::Secret(secret) => *secret.bytes()?,
                    KeySource::OldSite { address, owner } => KEYS
                        .with_borrow(|keys| keys.get(&address).copied())
                        .filter(|s| SigningKey::from_bytes(s).verifying_key().to_bytes() == owner)
                        .ok_or("no key")?,
                };
                let signer = signer(&secret)?;
                KEYS.with_borrow_mut(|keys| keys.insert(signer.site().to_string(), secret));
                Ok(SiteDelta {
                    owner: Some(signer.owner().clone()),
                    ..Default::default()
                })
            }
            SiteAction::SignRecords {
                site,
                config,
                pages,
            } => {
                let secret = KEYS
                    .with_borrow(|keys| keys.get(&site).copied())
                    .ok_or("no key")?;
                let signer = signer(&secret)?;
                SIGNED.set(SIGNED.get() + pages.len());
                let sign = |p: UnsignedPage| Ok((p.id, signer.sign_page(p.id, p.stamp, p.body)?));
                Ok(SiteDelta {
                    owner: Some(signer.owner().clone()),
                    config: config.map(|c| signer.sign_config(c)).transpose()?,
                    pages: pages.into_iter().map(sign).collect::<Result<_, String>>()?,
                })
            }
        }
    }

    pub async fn put(site: &SiteId, signed: &SiteState) -> Result<(), String> {
        if PUTS_FAIL.get() {
            return Err("the node is offline".into());
        }
        NET.with_borrow_mut(|net| match net.get_mut(site) {
            Some(held) => held.apply(site, signed.clone().into()),
            None => {
                signed.verify(site)?;
                net.insert(*site, signed.clone());
                Ok(())
            }
        })
    }

    pub fn update(site: &SiteId, delta: SiteDelta) {
        NET.with_borrow_mut(|net| {
            let held = net.get_mut(site).expect("an update needs a stored site");
            held.apply(site, delta).unwrap();
        });
    }

    pub async fn fetch(site: &SiteId) -> Result<Option<SiteState>, String> {
        Ok(on_net(site))
    }

    pub async fn pause() {
        play_delegate();
    }

    pub fn answered(_: SiteReply) {}
    pub fn awaited(_: &ContractInstanceId) -> Option<SiteId> {
        None
    }
    pub fn fetched(_: &ContractInstanceId, _: Option<SiteState>) {}
    pub fn stored(_: &ContractInstanceId) {}
}

fn on_net(site: &SiteId) -> Option<SiteState> {
    NET.with_borrow(|net| net.get(site).cloned())
}

fn delegate_key() -> DelegateKey {
    let code =
        DelegateCode::from(include_bytes!("../../public/contracts/site_delegate.wasm").to_vec());
    Delegate::from((&code, &Parameters::from(vec![])))
        .key()
        .clone()
}

/// Answer what the tab has asked the delegate, until it stops asking.
pub fn play_delegate() {
    let current = delegate_key();
    for _ in 0..30 {
        let sent = delegate::SENT_REQUESTS.with(|sent| std::mem::take(&mut *sent.borrow_mut()));
        if sent.is_empty() {
            return;
        }
        for (to, request) in sent {
            let reply = match request {
                _ if to != current => continue,
                DelegateRequest::StoreSiteState { .. } if BACKUPS_FAIL.get() => continue,
                DelegateRequest::GetKnownSites => {
                    DelegateResponse::KnownSites(LIST.with_borrow(Clone::clone))
                }
                DelegateRequest::StoreKnownSites { sites } => {
                    LIST.set(sites);
                    DelegateResponse::SitesStored
                }
                DelegateRequest::StoreSiteState {
                    prefix,
                    state_bytes,
                } => {
                    BACKUPS.with_borrow_mut(|b| b.insert(prefix, state_bytes));
                    DelegateResponse::SiteStateStored
                }
                DelegateRequest::GetSiteState { prefix } => {
                    match BACKUPS.with_borrow(|b| b.get(&prefix).cloned()) {
                        Some(state_bytes) => DelegateResponse::SiteState {
                            prefix,
                            state_bytes,
                        },
                        None => {
                            DelegateResponse::Error(format!("no backed-up state for site {prefix}"))
                        }
                    }
                }
                DelegateRequest::StoreSigningKey { key_bytes, prefix } => {
                    let secret = key_bytes.try_into().unwrap();
                    KEYS.with_borrow_mut(|keys| keys.insert(prefix.unwrap(), secret));
                    DelegateResponse::KeyStored
                }
                DelegateRequest::SignPage {
                    page_id,
                    title,
                    content,
                    updated_at,
                    order,
                    prefix,
                } => {
                    let secret = KEYS.with_borrow(|keys| keys[&prefix.unwrap()]);
                    let key = SigningKey::from_bytes(&secret);
                    let page =
                        v1::Page::new_with_order(page_id, title, content, updated_at, order, &key);
                    DelegateResponse::SignedPage { page_id, page }
                }
                DelegateRequest::SignConfig { config, prefix } => {
                    let secret = KEYS.with_borrow(|keys| keys[&prefix.unwrap()]);
                    let key = SigningKey::from_bytes(&secret);
                    DelegateResponse::SignedConfig(v1::SignedConfig::new(config, &key))
                }
                DelegateRequest::SignPageDeletion {
                    page_id,
                    deleted_at,
                    prefix,
                } => {
                    let secret = KEYS.with_borrow(|keys| keys[&prefix.unwrap()]);
                    let key = SigningKey::from_bytes(&secret);
                    let deletion = v1::SignedPageDeletion::new(page_id, deleted_at, &key);
                    DelegateResponse::SignedDeletion(deletion)
                }
                _ => continue,
            };
            let mut payload = vec![];
            ciborium::ser::into_writer(&reply, &mut payload).unwrap();
            let reply = ApplicationMessage::new(payload);
            delegate::handle_delegate_response(
                current.clone(),
                vec![OutboundDelegateMsg::ApplicationMessage(reply)],
            );
        }
    }
    panic!("the tab and the delegate never stopped talking");
}

/// Run `test` as one freshly opened tab. What the delegate and the network hold
/// stays.
fn in_tab<T>(test: impl FnOnce() -> T) -> T {
    delegate::SENT_REQUESTS.with(|sent| sent.borrow_mut().clear());
    delegate::UNSAVED.take();
    FLUSHING.take();
    moving::forget_tab();
    let mut dom = VirtualDom::new(|| rsx! {});
    dom.rebuild_in_place();
    dom.in_scope(ScopeId::ROOT, test)
}

/// A device that has nothing but the old key.
fn other_device() {
    KEYS.with_borrow_mut(|keys| keys.retain(|address, _| address.len() == 10));
    BACKUPS.with_borrow_mut(BTreeMap::clear);
    LIST.with_borrow_mut(Vec::clear);
}

const SECRET: [u8; 32] = [7; 32];

fn old_key() -> SigningKey {
    SigningKey::from_bytes(&SECRET)
}

fn old_prefix() -> String {
    v1::pubkey_to_prefix(&old_key().verifying_key())
}

fn new_site() -> SiteId {
    site_of_secret(&SECRET).unwrap()
}

fn old_page(id: u64, title: &str, content: &str, at: u64) -> v1::Page {
    v1::Page::new(id, title.into(), content.into(), at, &old_key())
}

fn edit_old(old: &mut v1::SiteState, id: u64, page: v1::Page) {
    old.upsert_page(id, page, &old_key().verifying_key())
        .unwrap();
}

const HIGH: u64 = 600;

/// Pages 1, 2 and [`HIGH`], and page 3 deleted.
fn old_site() -> v1::SiteState {
    let config = v1::SiteConfig {
        version: 1,
        name: "Mine".into(),
        description: String::new(),
    };
    let mut old = v1::SiteState::new(config, &old_key());
    edit_old(
        &mut old,
        1,
        old_page(1, "Home", "see [[2]] and [[600|high]]", 100),
    );
    edit_old(&mut old, 2, old_page(2, "Two", "two", 100));
    edit_old(&mut old, 3, old_page(3, "Three", "three", 100));
    edit_old(&mut old, HIGH, old_page(HIGH, "High", "high", 100));
    let deletion = v1::SignedPageDeletion::new(3, 200, &old_key());
    old.delete_page(&deletion, &old_key().verifying_key())
        .unwrap();
    old
}

fn open(state: v1::SiteState, role: SiteRole) {
    let prefix = v1::pubkey_to_prefix(&state.owner);
    if role == SiteRole::Owner {
        KEYS.with_borrow_mut(|keys| keys.insert(old_prefix(), SECRET));
    }
    let site = KnownSite {
        name: state.config.config.name.clone(),
        prefix: prefix.clone(),
        role,
        owner_pubkey: state.owner.to_bytes(),
        state,
        contract_key: Some(state::contract_key_from_prefix(&prefix)),
        second: None,
        moved_to: None,
    };
    state::SITES.write().insert(prefix.clone(), site);
    state::select_site(&prefix);
    moving::check_old_site(&prefix);
    play_delegate();
}

fn site(prefix: &str) -> KnownSite {
    state::SITES.read()[prefix].clone()
}

fn step() -> MoveStep {
    MOVE.read().clone().expect("the dialog is open").1
}

/// Confirm the move that the dialog offers, and return how it ended.
fn move_it() -> MoveStep {
    prepare_move(old_prefix());
    let MoveStep::Preview(preview) = step() else {
        panic!("no preview: {:?}", step());
    };
    start_move(old_prefix(), preview.own);
    play_delegate();
    step()
}

fn text(state: &SiteState, id: u64) -> &str {
    match &state.pages[&id].body {
        PageBody::Live { content, .. } => content,
        PageBody::Deleted => "(deleted)",
    }
}

#[test]
fn an_owner_moves_a_site_and_decides_about_what_was_left_out() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        assert!(can_move(&site(&old_prefix())));
        let new = new_site().to_string();
        assert_eq!(move_it(), MoveStep::Done(new.clone()));

        let stored = on_net(&new_site()).unwrap();
        stored.verify(&new_site()).unwrap();
        assert_eq!(stored.pages.keys().copied().collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(text(&stored, 3), "(deleted)");
        let old = site(&old_prefix());
        assert_eq!(delta_site_v2::moved_to(&old.state), Some(new_site()));
        assert_eq!(old.moved_to.as_deref(), Some(new.as_str()));
        assert_eq!(state::CURRENT_SITE.read().as_deref(), Some(new.as_str()));
        assert_eq!(*state::CURRENT_PAGE.read(), Some(1));
        assert!(!can_move(&old));

        // The page with the high number waits for the owner.
        let left = LEFTOVERS.read()[&new].clone();
        assert_eq!(left.left_out.len(), 1);
        assert_eq!(left.left_out[0].1.content, "high");
        assert!(left.late.is_empty());
        decide_left_out(&new, HIGH, true);
        let stored = on_net(&new_site()).unwrap();
        assert_eq!(text(&stored, 501), "high");
        assert_eq!(text(&stored, 1), "see [[2]] and [[501|high]]");
        assert!(!LEFTOVERS.read().contains_key(&new));
        play_delegate();
    });
    // The choice outlasts the tab.
    in_tab(|| {
        delegate::save_known_sites();
        play_delegate();
        let new = new_site().to_string();
        assert_eq!(get(&new).unwrap().handled, [(HIGH, Some(501))].into());
        assert!(!LEFTOVERS.read().contains_key(&new));
        let old = &state::SITES.read()[&old_prefix()];
        assert_eq!(old.moved_to.as_deref(), Some(new.as_str()));
    });
}

#[test]
fn a_page_deleted_just_before_the_move_stays_deleted() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        // The delegate's copy still has the page.
        let mut copy = vec![];
        ciborium::ser::into_writer(&old_site(), &mut copy).unwrap();
        BACKUPS.with_borrow_mut(|b| b.insert(old_prefix(), copy));
        state::delete_page(2);
        play_delegate();
        let new = new_site().to_string();
        assert_eq!(move_it(), MoveStep::Done(new));
        assert_eq!(text(&on_net(&new_site()).unwrap(), 2), "(deleted)");
    });
}

#[test]
fn a_stored_key_is_matched_to_the_format_of_its_address() {
    use super::super::delegate_migration::signing_key_site;
    let new = new_site().to_string();
    let other = site_of_secret(&[8; 32]).unwrap().to_string();
    assert_eq!(signing_key_site(&SECRET, &new), Some(new));
    assert_eq!(signing_key_site(&SECRET, &old_prefix()), Some(old_prefix()));
    assert_eq!(signing_key_site(&SECRET, &other), Some(old_prefix()));
}

#[test]
fn an_interrupted_move_can_be_finished() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        PUTS_FAIL.set(true);
        assert!(matches!(move_it(), MoveStep::Failed(_)));
        // Nobody is sent to an address where nothing is stored.
        let old = site(&old_prefix());
        assert_eq!(delta_site_v2::moved_to(&old.state), None);
        assert_eq!(old.moved_to, None);
        play_delegate();
    });
    PUTS_FAIL.set(false);
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        delegate::save_known_sites();
        play_delegate();
        let new = new_site().to_string();
        let from = Some(old_prefix());
        assert_eq!(unfinished_move(&site(&old_prefix())), from);
        assert_eq!(unfinished_move(&site(&new)), from);
        SIGNED.set(0);
        assert_eq!(move_it(), MoveStep::Done(new.clone()));
        assert_eq!(unfinished_move(&site(&new)), None);
        assert_eq!(SIGNED.get(), 0, "what was signed is not signed again");
        assert!(on_net(&new_site()).is_some());
    });
}

#[test]
fn another_device_follows_and_can_bring_over_late_changes() {
    let mut late = in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        site(&old_prefix()).state
    });
    let new = new_site().to_string();
    other_device();
    edit_old(&mut late, 2, old_page(2, "Two", "late", 300));
    in_tab(|| {
        open(late, SiteRole::Owner);
        // It followed the pointer by itself, and has the key.
        assert_eq!(state::CURRENT_SITE.read().as_deref(), Some(new.as_str()));
        assert_eq!(site(&new).role, SiteRole::Owner);
        assert_eq!(text(&on_net(&new_site()).unwrap(), 2), "two");
        assert_eq!(LEFTOVERS.read()[&new].late.len(), 1);
        assert_eq!(move_it(), MoveStep::Done(new.clone()));
        assert_eq!(text(&on_net(&new_site()).unwrap(), 2), "late");
        assert!(LEFTOVERS.read()[&new].late.is_empty());
    });
}

/// The old site after its owner moved it on another device.
fn moved_elsewhere() -> v1::SiteState {
    let moved = in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        site(&old_prefix()).state
    });
    other_device();
    moved
}

#[test]
fn an_owner_whose_key_comes_late_still_owns_the_moved_site() {
    let moved = moved_elsewhere();
    let new = new_site().to_string();
    in_tab(|| {
        open(moved.clone(), SiteRole::Owner);
        KEYS.with_borrow_mut(BTreeMap::clear);
        state::SITES.write().remove(&new);
        state::SITES
            .write()
            .get_mut(&old_prefix())
            .unwrap()
            .moved_to = None;
        moving::check_old_site(&old_prefix());
        // Without the key, the old site stays.
        assert_eq!(site(&old_prefix()).moved_to, None);
        assert!(!state::SITES.read().contains_key(&new));
        delegate::store_signing_key(&SECRET, Some(&old_prefix()));
        play_delegate();
        assert_eq!(site(&old_prefix()).moved_to, Some(new.clone()));
        assert_eq!(site(&new).role, SiteRole::Owner);
        assert!(listed_as_owner(&new));
    });
}

fn listed_as_owner(prefix: &str) -> bool {
    LIST.with_borrow(|list| list.iter().any(|r| r.prefix == prefix && r.is_owner))
}

#[test]
fn a_visitor_who_imports_the_old_key_owns_the_moved_site() {
    let moved = moved_elsewhere();
    KEYS.with_borrow_mut(BTreeMap::clear);
    let new = new_site().to_string();
    in_tab(|| {
        open(moved.clone(), SiteRole::Visitor);
        assert_eq!(site(&new).role, SiteRole::Visitor);
        let export = v1::SiteKeyExport {
            signing_key: SECRET.to_vec(),
            owner_pubkey: old_key().verifying_key().to_bytes().to_vec(),
            prefix: old_prefix(),
            name: "Mine".into(),
        };
        state::import_site_key(export.to_armored()).unwrap();
        play_delegate();
        // The network's copy of the old site arrives last.
        state::SITES.write().get_mut(&old_prefix()).unwrap().state = moved.clone();
        moving::check_old_site(&old_prefix());
        play_delegate();
        assert_eq!(site(&new).role, SiteRole::Owner);
        assert!(listed_as_owner(&new));
        assert_eq!(state::CURRENT_SITE.read().as_deref(), Some(new.as_str()));
    });
}

#[test]
fn a_role_that_comes_late_reaches_the_moved_site() {
    let moved = moved_elsewhere();
    in_tab(|| {
        open(moved, SiteRole::Visitor);
        KEYS.with_borrow_mut(|keys| keys.insert(old_prefix(), SECRET));
        LIST.with_borrow_mut(|list| {
            let old = list.iter_mut().find(|r| r.prefix == old_prefix());
            old.unwrap().is_owner = true;
        });
        delegate::handle_delegate_response(delegate_key(), vec![]);
        play_delegate();
        assert_eq!(site(&new_site().to_string()).role, SiteRole::Owner);
        assert!(listed_as_owner(&new_site().to_string()));
    });
}

#[test]
fn a_move_needs_the_key_of_the_copy() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        KEYS.with_borrow_mut(|keys| keys.insert(old_prefix(), [8; 32]));
        assert!(matches!(move_it(), MoveStep::Failed(_)));
        assert!(NET.with_borrow(BTreeMap::is_empty));
        assert_eq!(state::SITES.read().len(), 1);
    });
}

#[test]
fn a_key_is_only_imported_for_the_site_it_belongs_to() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        let key = SigningKey::from_bytes(&[8; 32]).verifying_key();
        for prefix in [new_site().to_string(), old_prefix()] {
            let export = v1::SiteKeyExport {
                signing_key: vec![8; 32],
                owner_pubkey: key.to_bytes().to_vec(),
                prefix: prefix.clone(),
                name: "Mine".into(),
            };
            assert!(state::import_site_key(export.to_armored()).is_err());
            play_delegate();
            assert_eq!(KEYS.with_borrow(|keys| keys[&prefix]), SECRET);
        }
        assert!(site(&new_site().to_string()).second.is_some());
    });
}

#[test]
fn a_key_exported_without_its_owner_can_still_be_imported() {
    in_tab(|| {
        let export = v1::SiteKeyExport {
            signing_key: SECRET.to_vec(),
            owner_pubkey: vec![0; 32],
            prefix: old_prefix(),
            name: "Mine".into(),
        };
        state::import_site_key(export.to_armored()).unwrap();
        play_delegate();
        assert_eq!(KEYS.with_borrow(|keys| keys[&old_prefix()]), SECRET);
        let owner = old_key().verifying_key().to_bytes();
        assert_eq!(site(&old_prefix()).owner_pubkey, owner);
    });
}

#[test]
fn an_edit_is_only_called_saved_once_the_delegate_has_it() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        let new = new_site().to_string();
        let notice = || state::NOTICE.write().take().unwrap_or_default();
        let lose = || delegate::SENT_REQUESTS.with(|sent| sent.borrow_mut().clear());
        let keys = KEYS.take();
        // The connection is lost, so neither request reaches the delegate.
        rename(&new, "Renamed".into());
        lose();
        assert!(notice().contains("only in this tab"));
        // Sent again, but the delegate never gets it.
        BACKUPS_FAIL.set(true);
        delegate::handle_delegate_response(delegate_key(), vec![]);
        play_delegate();
        notice();
        start_flush(&new);
        assert!(notice().contains("only in this tab"));
        BACKUPS_FAIL.set(false);
        // It is back, but the key is not usable yet.
        delegate::handle_delegate_response(delegate_key(), vec![]);
        play_delegate();
        let saved = BACKUPS.with_borrow(|b| b[&new].clone());
        let saved: Second = from_reader(saved.as_slice()).unwrap();
        assert_eq!(saved.pending_config.unwrap().name, "Renamed");
        rename(&new, "Again".into());
        play_delegate();
        notice();
        start_flush(&new);
        assert!(notice().contains("saved on this device"));
        // Connected again with the key, it is published without another edit.
        KEYS.set(keys);
        delegate::handle_delegate_response(delegate_key(), vec![]);
        play_delegate();
        assert_eq!(on_net(&new_site()).unwrap().config.config.name, "Again");
    });
}

#[test]
fn an_owner_never_follows_to_an_address_of_another_key() {
    // A site of another key that names this owner, and a pointer to it.
    let signer = SiteSigner::from_seed(&seed_from_v1(&[8; 32])).unwrap();
    let other = signer.site();
    let config = SiteConfig {
        version: 1,
        name: "Other".into(),
        description: String::new(),
        moved_from: Some(old_key().verifying_key().to_bytes()),
    };
    let foreign = SiteDelta {
        owner: Some(signer.owner().clone()),
        config: Some(signer.sign_config(config).unwrap()),
        ..Default::default()
    };
    let foreign = SiteState::from_delta(&other, foreign).unwrap();
    NET.with_borrow_mut(|net| net.insert(other, foreign));
    let (title, content) = delta_site_v2::pointer_text(&other);
    let mut old = old_site();
    edit_old(&mut old, 0, old_page(0, &title, &content, 300));

    // This device followed as a visitor, before it had the key.
    in_tab(|| {
        open(old.clone(), SiteRole::Visitor);
        assert_eq!(site(&old_prefix()).moved_to, Some(other.to_string()));
        KEYS.with_borrow_mut(|keys| keys.insert(old_prefix(), SECRET));
        let role = |role| state::SITES.write().get_mut(&old_prefix()).unwrap().role = role;
        role(SiteRole::Owner);
        moving::check_old_site(&old_prefix());
        play_delegate();
        assert_eq!(site(&old_prefix()).moved_to, None);
        assert!(state::NOTICE.write().take().is_some());
        moving::check_old_site(&old_prefix());
        assert_eq!(*state::NOTICE.read(), None, "it is said once");
    });
    in_tab(|| {
        open(old, SiteRole::Owner);
        assert_eq!(site(&old_prefix()).moved_to, None);
        assert_eq!(
            state::CURRENT_SITE.read().as_deref(),
            Some(old_prefix().as_str())
        );
        // The real move is still possible, and wins.
        let new = new_site().to_string();
        assert_eq!(move_it(), MoveStep::Done(new.clone()));
        let old = site(&old_prefix());
        assert_eq!(old.moved_to, Some(new));
        assert_eq!(delta_site_v2::moved_to(&old.state), Some(new_site()));
    });
}

#[test]
fn a_pointer_that_got_lost_is_published_again() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        // The network has the old site without the pointer.
        let lost = |s: &mut KnownSite| s.state = old_site();
        lost(state::SITES.write().get_mut(&old_prefix()).unwrap());
        moving::check_old_site(&old_prefix());
        play_delegate();
        let old = site(&old_prefix());
        assert_eq!(delta_site_v2::moved_to(&old.state), Some(new_site()));
    });
}

#[test]
fn an_unsigned_edit_and_a_choice_survive_a_tab_that_has_not_seen_them() {
    let new = new_site().to_string();
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        decide_left_out(&new, HIGH, false);
        play_delegate();
        let mut saved: Second =
            from_reader(BACKUPS.with_borrow(|b| b[&new].clone()).as_slice()).unwrap();
        let edit = UnsignedPage {
            id: 1,
            stamp: state::now_secs() + 5,
            body: PageBody::Live {
                title: "Home".into(),
                content: "unsigned".into(),
                order: 10,
            },
        };
        saved.pending.insert(1, edit);
        let mut bytes = vec![];
        ciborium::ser::into_writer(&saved, &mut bytes).unwrap();
        BACKUPS.with_borrow_mut(|b| b.insert(new.clone(), bytes));
    });
    in_tab(|| {
        // A link opens the site before the list arrives.
        state::visit_site(new.clone());
        received_whole(&new, &new_site(), on_net(&new_site()).unwrap());
        play_delegate();
        assert_eq!(get(&new).unwrap().handled, [(HIGH, None)].into());
        assert_eq!(site(&new).role, SiteRole::Owner);
        assert_eq!(text(&on_net(&new_site()).unwrap(), 1), "unsigned");
    });
}

fn earlier_delegate_says(reply: DelegateResponse) {
    let (key, code) = delegate::LEGACY_DELEGATES[11];
    let mut payload = vec![];
    ciborium::ser::into_writer(&reply, &mut payload).unwrap();
    delegate::handle_delegate_response(
        DelegateKey::new(key, freenet_stdlib::prelude::CodeHash::new(code)),
        vec![OutboundDelegateMsg::ApplicationMessage(
            ApplicationMessage::new(payload),
        )],
    );
    play_delegate();
}

#[test]
fn only_what_is_signed_is_taken_from_an_earlier_delegate() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        let new = new_site().to_string();
        let before = get(&new).unwrap();
        let (signed, published) = (SIGNED.get(), on_net(&new_site()).unwrap());

        // Edits, a name and a choice without a signature, and a page with one.
        let mut copy = before.clone();
        let edit = |id: u64, text: &str| UnsignedPage {
            id,
            stamp: u64::MAX / 2,
            body: PageBody::Live {
                title: "Title".into(),
                content: text.into(),
                order: 0,
            },
        };
        copy.pending.insert(1, edit(1, "not signed"));
        let mut config = before.signed.clone().unwrap().config.config;
        config.version += 5;
        config.name = "Not signed".into();
        copy.pending_config = Some(config);
        copy.handled.insert(HIGH, None);
        let signer = SiteSigner::from_seed(&seed_from_v1(&SECRET)).unwrap();
        let page = edit(2, "signed");
        let page = signer.sign_page(page.id, page.stamp, page.body).unwrap();
        copy.signed.as_mut().unwrap().pages.insert(2, page);
        let mut state_bytes = vec![];
        ciborium::ser::into_writer(&copy, &mut state_bytes).unwrap();
        earlier_delegate_says(DelegateResponse::SiteState {
            prefix: new.clone(),
            state_bytes,
        });

        let after = get(&new).unwrap();
        assert!(after.pending.is_empty() && after.pending_config.is_none());
        assert_eq!(after.handled, before.handled);
        assert_eq!(SIGNED.get(), signed);
        let now = on_net(&new_site()).unwrap();
        assert_eq!(text(&now, 1), text(&published, 1));
        assert_eq!(now.config.config.name, published.config.config.name);
        assert_eq!(text(&now, 2), "signed");
    });
}

#[test]
fn left_out_pages_can_be_added_in_any_order() {
    in_tab(|| {
        let mut old = old_site();
        edit_old(&mut old, 501, old_page(501, "A", "a", 100));
        edit_old(&mut old, 502, old_page(502, "B", "b", 100));
        edit_old(&mut old, 2, old_page(2, "Two", "[[501]] [[502]]", 150));
        open(old, SiteRole::Owner);
        move_it();
        let new = new_site().to_string();
        decide_left_out(&new, 502, true);
        decide_left_out(&new, 501, true);
        let stored = on_net(&new_site()).unwrap();
        assert_eq!(text(&stored, 503), "b");
        assert_eq!(text(&stored, 504), "a");
        assert_eq!(text(&stored, 2), "[[504]] [[503]]");
    });
}

#[test]
fn a_visitor_follows_a_confirmed_move_and_no_later_one() {
    let moved = in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        site(&old_prefix()).state
    });
    let new = new_site().to_string();
    other_device();
    in_tab(|| {
        open(moved.clone(), SiteRole::Visitor);
        assert_eq!(state::CURRENT_SITE.read().as_deref(), Some(new.as_str()));
        assert_eq!(site(&new).role, SiteRole::Visitor);
        assert!(state::NOTICE.read().is_none());
        assert!(LEFTOVERS.read().is_empty());

        // The old key now names another site, which confirms it.
        let other = SiteSigner::from_seed(&[9; 32]).unwrap();
        let config = SiteConfig {
            version: 1,
            name: "Other".into(),
            description: String::new(),
            moved_from: Some(moved.owner.to_bytes()),
        };
        let state = other.new_site(config).unwrap();
        NET.with_borrow_mut(|net| net.insert(other.site(), state));
        let (title, content) = delta_site_v2::pointer_text(&other.site());
        let mut state = moved.clone();
        edit_old(&mut state, 0, old_page(0, &title, &content, u64::MAX / 2));
        state::SITES.write().get_mut(&old_prefix()).unwrap().state = state;
        moving::check_old_site(&old_prefix());
        assert!(state::NOTICE.read().as_ref().unwrap().contains(&new));
        state::select_site(&old_prefix());
        assert_eq!(state::CURRENT_SITE.read().as_deref(), Some(new.as_str()));
    });
}

#[test]
fn a_pointer_that_the_new_site_does_not_confirm_is_not_followed() {
    in_tab(|| {
        let other = SiteSigner::from_seed(&[9; 32]).unwrap();
        let config = SiteConfig {
            version: 1,
            name: "Other".into(),
            description: String::new(),
            moved_from: None,
        };
        let state = other.new_site(config).unwrap();
        NET.with_borrow_mut(|net| net.insert(other.site(), state));
        let (title, content) = delta_site_v2::pointer_text(&other.site());
        let mut old = old_site();
        edit_old(&mut old, 0, old_page(0, &title, &content, 300));
        open(old, SiteRole::Visitor);
        assert_eq!(site(&old_prefix()).moved_to, None);
        assert_eq!(state::CURRENT_SITE.read().clone(), Some(old_prefix()));
        assert!(state::NOTICE.read().is_some());
    });
}

#[test]
fn a_move_starts_from_this_devices_own_copy() {
    in_tab(|| {
        let mut own = old_site();
        edit_old(&mut own, 2, old_page(2, "Two", "mine", 500));
        let mut seen = old_site();
        edit_old(&mut seen, 1, old_page(1, "Home", "newer", 400));
        edit_old(&mut seen, 2, old_page(2, "Two", "same time", 500));
        let mut bytes = vec![];
        ciborium::ser::into_writer(&own, &mut bytes).unwrap();
        open(seen, SiteRole::Owner);
        BACKUPS.with_borrow_mut(|b| b.insert(old_prefix(), bytes));
        assert!(matches!(move_it(), MoveStep::Done(_)));
        let stored = on_net(&new_site()).unwrap();
        assert_eq!(text(&stored, 1), "newer");
        assert_eq!(text(&stored, 2), "mine");
    });
}

#[test]
fn a_site_that_deleted_page_0_moves_without_a_pointer() {
    in_tab(|| {
        let mut old = old_site();
        let deletion = v1::SignedPageDeletion::new(0, 200, &old_key());
        old.delete_page(&deletion, &old_key().verifying_key())
            .unwrap();
        open(old, SiteRole::Owner);
        prepare_move(old_prefix());
        assert!(matches!(step(), MoveStep::Preview(p) if !p.can_point));
        let new = new_site().to_string();
        assert_eq!(move_it(), MoveStep::Done(new.clone()));
        assert_eq!(site(&old_prefix()).moved_to, Some(new));
    });
}

#[test]
fn a_new_page_never_gets_the_number_of_one_that_is_being_deleted() {
    for counter in [3, state::MAX_COUNTED_PAGE_ID + 1] {
        in_tab(|| {
            let mut old = old_site();
            old.pages.retain(|id, _| *id <= 2);
            assert!(old.pages.contains_key(&2));
            old.deleted_pages.clear();
            old.next_page_id = counter;
            open(old, SiteRole::Owner);
            state::delete_page(2);
            // The delegate has not signed the deletion yet.
            assert_eq!(state::add_page("Third".into()), Some(3));
            play_delegate();
            let old = site(&old_prefix()).state;
            assert!(old.deleted_pages.contains_key(&2));
            assert_eq!(old.pages[&3].title, "Third");
        });
    }
}

#[test]
fn a_new_site_can_be_created_edited_and_loaded_again() {
    let prefix = in_tab(|| {
        state::create_new_site("Fresh".into());
        let prefix = state::CURRENT_SITE.read().clone().unwrap();
        let address = address(&prefix).unwrap();
        state::add_page("Second".into()).unwrap();
        state::rename_page(2, "Renamed".into());
        state::swap_page_order(1, 2);
        state::rename_site(&prefix, "New name".into());
        play_delegate();
        let stored = on_net(&address).unwrap();
        assert_eq!(stored.config.config.name, "New name");
        assert!(
            matches!(&stored.pages[&2].body, PageBody::Live { title, .. } if title == "Renamed")
        );
        state::delete_page(2);
        assert_eq!(text(&on_net(&address).unwrap(), 2), "(deleted)");
        assert_eq!(state::add_page("Third".into()), Some(3));
        let second = get(&prefix).unwrap();
        assert_eq!(second.signed, on_net(&address));
        assert!(second.pending.is_empty() && second.pending_config.is_none());
        play_delegate();
        prefix
    });
    // The network lost the site. The delegate's copy brings it back.
    let address = address(&prefix).unwrap();
    let stored = NET.with_borrow_mut(|net| net.remove(&address)).unwrap();
    in_tab(|| {
        delegate::save_known_sites();
        play_delegate();
        assert_eq!(get(&prefix).unwrap().signed, Some(stored.clone()));
        let gone = ContractResponse::NotFound {
            instance_id: *contract_key(&address).id(),
        };
        assert!(take_response(gone).is_none());
        assert_eq!(on_net(&address), Some(stored));
    });
}

#[test]
fn an_edit_that_could_not_be_signed_is_kept_and_signed_later() {
    let prefix = in_tab(|| {
        state::create_new_site("Fresh".into());
        let prefix = state::CURRENT_SITE.read().clone().unwrap();
        let key = KEYS.with_borrow_mut(|keys| keys.remove(&prefix)).unwrap();
        state::rename_page(1, "Edited".into());
        assert!(state::NOTICE.read().is_some());
        assert_eq!(site(&prefix).state.pages[&1].title, "Edited");
        play_delegate();
        KEYS.with_borrow_mut(|keys| keys.insert(prefix.clone(), key));
        prefix
    });
    in_tab(|| {
        delegate::save_known_sites();
        play_delegate();
        let second = get(&prefix).unwrap();
        assert!(second.pending.is_empty());
        let stored = on_net(&address(&prefix).unwrap());
        assert_eq!(second.signed, stored);
        assert!(
            matches!(&stored.unwrap().pages[&1].body, PageBody::Live { title, .. } if title == "Edited")
        );
    });
}

#[test]
fn the_networks_copy_is_merged_and_gets_what_it_lacks() {
    in_tab(|| {
        state::create_new_site("Fresh".into());
        let prefix = state::CURRENT_SITE.read().clone().unwrap();
        let address = address(&prefix).unwrap();
        let first = on_net(&address).unwrap();
        state::add_page("Second".into()).unwrap();
        // The network went back to an earlier copy.
        NET.with_borrow_mut(|net| net.insert(address, first.clone()));
        let mut bytes = vec![];
        ciborium::ser::into_writer(&first, &mut bytes).unwrap();
        let response = |state| ContractResponse::GetResponse {
            key: contract_key(&address),
            contract: None,
            state: WrappedState::new(state),
        };
        assert!(take_response(response(bytes)).is_none());
        assert_eq!(on_net(&address).unwrap().pages.len(), 2);
        let before = get(&prefix);
        assert!(take_response(response(b"junk".to_vec())).is_none());
        assert_eq!(get(&prefix), before);
    });
}

#[test]
fn a_site_key_can_be_exported_and_imported() {
    let new = new_site().to_string();
    let token = export_key(&new, "Mine", &SECRET);
    assert!(v1::SiteKeyExport::from_armored(&token).is_err());
    in_tab(|| {
        state::import_site_key(token).unwrap();
        assert_eq!(site(&new).role, SiteRole::Owner);
        assert_eq!(KEYS.with_borrow(|keys| keys[&new]), SECRET);
    });
    in_tab(|| {
        let wrong = export_key(&new, "Mine", &[8; 32]);
        state::import_site_key(wrong).unwrap();
        assert!(state::SITES.read().is_empty());
        assert!(state::NOTICE.read().is_some());
    });
}

#[test]
fn links_use_both_kinds_of_address() {
    let new = new_site().to_string();
    let route = state::parse_hash_route(&format!("#{new}/2/two"));
    assert_eq!(route, Some((new.clone(), Some(2))));
    assert!(state::parse_hash_route("#abcdefghij").is_some());
    assert!(state::parse_hash_route(&format!("#{}", &new[..20])).is_none());
}

#[test]
fn links_are_rewritten_only_where_they_must_be() {
    let own: Renumbered = [(600, Some(501)), (700, None)].into();
    let moves = [("abcdefghij".to_string(), ("NEW".to_string(), own.clone()))].into();
    let rewrite = |text: &str| rewrite_links(text, &own, &moves);
    for (before, after) in [
        ("[[600]] [[600|a]] [[2]]", "[[501]] [[501|a]] [[2]]"),
        ("[a](#abcdefghij/2/two) \u{e9}", "[a](#NEW/2/two) \u{e9}"),
        ("x/#abcdefghij/600/t)", "x/#NEW/501/t)"),
        ("(#/abcdefghij/700/t) [[2]]", "(#NEW) [[2]]"),
        ("#abcdefghij", "#NEW"),
    ] {
        assert_eq!(rewrite(before).as_deref(), Some(after), "{before}");
    }
    for same in [
        "[[700]]",
        "[[6000]]",
        "[[600 x]]",
        "#abcdefghijk",
        "abcdefghij",
        "# [ [[",
        "",
    ] {
        assert_eq!(rewrite(same), None, "{same}");
    }
}

#[test]
fn links_to_sites_that_moved_are_updated_on_request() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        move_it();
        let new = new_site().to_string();
        state::create_new_site("Linking".into());
        let linking = state::CURRENT_SITE.read().clone().unwrap();
        *state::EDITOR_TITLE.write() = "Home".into();
        *state::EDITOR_CONTENT.write() = format!("[a](#{}/2/two)", old_prefix());
        state::save_current_page();
        assert_eq!(pages_with_old_links(&site(&linking)), [1]);
        update_old_links(&linking);
        let stored = on_net(&address(&linking).unwrap()).unwrap();
        assert_eq!(text(&stored, 1), format!("[a](#{new}/2/two)"));
        assert!(pages_with_old_links(&site(&linking)).is_empty());
    });
}

/// The delegate's copy of the old site, which must be valid.
fn old_backup() -> v1::SiteState {
    let bytes = BACKUPS.with_borrow(|b| b.get(&old_prefix()).cloned());
    let copy: v1::SiteState = from_reader(bytes.expect("no backup").as_slice()).unwrap();
    let params = v1::SiteParameters::from_owner(&copy.owner);
    copy.verify(&params).expect("the backup is not valid");
    copy
}

fn store_old_backup(copy: &v1::SiteState) {
    let mut bytes = vec![];
    ciborium::ser::into_writer(copy, &mut bytes).unwrap();
    BACKUPS.with_borrow_mut(|b| b.insert(old_prefix(), bytes));
}

#[test]
fn every_edit_of_an_old_site_is_backed_up() {
    let edits: [(&str, fn()); 4] = [
        ("a changed page", || state::rename_page(1, "Edited".into())),
        ("a new page", || {
            state::add_page("New".into()).unwrap();
        }),
        ("a deleted page", || state::delete_page(2)),
        ("a new name", || {
            state::rename_site(&old_prefix(), "Renamed".into())
        }),
    ];
    for (what, edit) in edits {
        BACKUPS.with_borrow_mut(BTreeMap::clear);
        in_tab(|| {
            open(old_site(), SiteRole::Owner);
            edit();
            play_delegate();
            let backup = BACKUPS.with_borrow(|b| b.contains_key(&old_prefix()));
            assert!(backup, "{what} is not backed up");
            assert_ne!(old_backup(), old_site(), "{what}");
            assert_eq!(old_backup(), site(&old_prefix()).state, "{what}");
        });
    }
}

/// An edit is shown before it is signed. A copy with such a page or config is
/// refused as a whole when it is restored.
#[test]
fn a_backup_has_the_last_signed_version_of_an_unsigned_edit() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        state::rename_page(1, "Signed".into());
        play_delegate();
        state::SITES.with_mut(|sites| {
            let shown = &mut sites.get_mut(&old_prefix()).unwrap().state;
            shown.config.config.name = "Unsigned".into();
            shown.config.config.version += 1;
            let page = shown.pages.get_mut(&1).unwrap();
            page.title = "Unsigned".into();
            page.updated_at += 1;
        });
        state::rename_page(2, "Also signed".into());
        play_delegate();
        let backup = old_backup();
        assert_eq!(backup.config.config.name, "Mine");
        assert_eq!(backup.pages[&1].title, "Signed");
        assert_eq!(backup.pages[&2].title, "Also signed");
    });
}

#[test]
fn a_backup_that_is_not_valid_is_repaired() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        let mut broken = old_site();
        edit_old(&mut broken, 7, old_page(7, "Only here", "", 100));
        broken.pages.get_mut(&1).unwrap().updated_at = u64::MAX;
        broken.config.config.version += 1;
        store_old_backup(&broken);
        state::rename_page(2, "Edited".into());
        play_delegate();
        let backup = old_backup();
        assert_eq!(backup.pages[&1], old_site().pages[&1]);
        assert_eq!(backup.pages[&2].title, "Edited");
        assert_eq!(backup.pages[&7].title, "Only here");
    });
}

#[test]
fn a_backup_keeps_edits_that_this_tab_has_not_seen() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        let mut other_tab = old_site();
        edit_old(&mut other_tab, 1, old_page(1, "Other tab", "", 300));
        store_old_backup(&other_tab);
        state::rename_page(2, "This tab".into());
        play_delegate();
        assert_eq!(old_backup().pages[&1].title, "Other tab");
        assert_eq!(old_backup().pages[&2].title, "This tab");
        assert_eq!(site(&old_prefix()).state, old_backup());
    });
}

#[test]
fn importing_the_key_of_a_listed_site_keeps_its_pages() {
    in_tab(|| {
        let mut edited = old_site();
        edit_old(&mut edited, 1, old_page(1, "Not on the network", "", 300));
        open(edited.clone(), SiteRole::Visitor);
        let export = v1::SiteKeyExport {
            prefix: old_prefix(),
            name: "Older name".into(),
            signing_key: SECRET.to_vec(),
            owner_pubkey: old_key().verifying_key().to_bytes().to_vec(),
        };
        state::import_site_key(export.to_armored()).unwrap();
        let known = site(&old_prefix());
        assert_eq!(known.role, SiteRole::Owner);
        assert_eq!(known.state, edited);
        assert_eq!(known.name, "Mine");
    });
}

/// Every edit reads the backup, so an answer can come while a deletion is still
/// being signed.
#[test]
fn a_page_being_deleted_is_not_restored_from_the_backup() {
    in_tab(|| {
        open(old_site(), SiteRole::Owner);
        let mut other_tab = old_site();
        edit_old(&mut other_tab, 7, old_page(7, "Other tab", "", 300));
        store_old_backup(&other_tab);
        state::delete_page(2);
        let signing = delegate::SENT_REQUESTS.with(|sent| std::mem::take(&mut *sent.borrow_mut()));
        delegate::backup_site(&old_prefix());
        play_delegate();
        let pages = site(&old_prefix()).state.pages;
        assert!(!pages.contains_key(&2), "the deleted page came back");
        assert!(pages.contains_key(&7));
        assert!(old_backup().pages.contains_key(&2), "not deleted yet");

        delegate::SENT_REQUESTS.with(|sent| *sent.borrow_mut() = signing);
        play_delegate();
        assert!(!old_backup().pages.contains_key(&2));
        assert!(old_backup().deleted_pages.contains_key(&2));
    });
}
