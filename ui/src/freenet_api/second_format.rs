//! Sites in the second format (`v2/`), which have the longer addresses.
//!
//! Such a site is in `SITES` like any other, with [`Second`] in
//! `KnownSite::second`. Its `KnownSite::state` is only a view of that for the
//! components: it has no valid signatures and never leaves this tab.

use super::delegate;
use crate::state::{self, KnownSite, SiteRole};
use ciborium::de::from_reader;
use delta_core as v1;
use delta_delegate_protocol::{batches, KeySource, Secret, SiteAction};
use delta_site_v2::{
    PageBody, PageId, SiteConfig, SiteDelta, SiteId, SiteState, UnsignedPage, MAX_CARRIED_PAGE_ID,
    MAX_PAGE_ID,
};
use dioxus::prelude::*;
use freenet_stdlib::client_api::ContractResponse;
use freenet_stdlib::prelude::{
    ContractCode, ContractInstanceId, ContractKey, Parameters, UpdateData,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const CONTRACT_WASM: &[u8] = include_bytes!("../../public/contracts/site_contract_v2.wasm");

/// What this device knows of a second-format site. The delegate keeps a copy.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Second {
    /// Verified, and `None` until it has been loaded.
    pub signed: Option<SiteState>,
    /// The owner's edits that are not in `signed` yet.
    pub pending: BTreeMap<PageId, UnsignedPage>,
    pub pending_config: Option<SiteConfig>,
    /// Pages that a move left out and the owner has decided about, with the
    /// number of the page that was made of each, if any.
    pub handled: BTreeMap<PageId, Option<PageId>>,
    /// Whether the network has the site, once we know.
    #[serde(skip)]
    pub on_network: Option<bool>,
}

fn beats(a: &UnsignedPage, stamp: u64, body: &PageBody) -> bool {
    let deleted = |b: &PageBody| matches!(b, PageBody::Deleted);
    (deleted(&a.body), a.stamp) > (deleted(body), stamp)
}

impl Second {
    /// Whether `page` is newer than what is signed.
    pub fn lacks(&self, page: &UnsignedPage) -> bool {
        let held = self.signed.as_ref().and_then(|s| s.pages.get(&page.id));
        held.is_none_or(|held| beats(page, held.stamp, &held.body))
    }

    /// The number for a new page, or `None` if all have been used.
    pub fn next_page_id(&self) -> Option<PageId> {
        let next = self.signed.as_ref()?.next_page_id()?;
        let pending = self.pending.keys().next_back().map_or(0, |id| id + 1);
        Some(next.max(pending)).filter(|&id| id <= MAX_PAGE_ID)
    }

    /// Merge verified records in, or fail and change nothing.
    pub fn apply(&mut self, site: &SiteId, delta: SiteDelta) -> Result<(), String> {
        match &mut self.signed {
            Some(signed) => signed.apply(site, delta)?,
            None => self.signed = Some(SiteState::from_delta(site, delta)?),
        }
        let signed = self.signed.as_ref();
        let version = signed.map_or(0, |s| s.config.config.version);
        self.pending_config.take_if(|c| c.version <= version);
        let mut pending = std::mem::take(&mut self.pending);
        pending.retain(|_, page| self.lacks(page));
        self.pending = pending;
        Ok(())
    }

    fn restore(&mut self, site: &SiteId, saved: Second) -> Result<(), String> {
        if let Some(signed) = saved.signed {
            self.apply(site, signed.into())?;
        }
        for (id, page) in saved.pending {
            let newer = self
                .pending
                .get(&id)
                .is_none_or(|held| beats(&page, held.stamp, &held.body));
            if newer && self.lacks(&page) {
                self.pending.insert(id, page);
            }
        }
        let version = self.signed.as_ref().map_or(0, |s| s.config.config.version);
        if self.pending_config.is_none() {
            self.pending_config = saved.pending_config.filter(|c| c.version > version);
        }
        for (id, made) in saved.handled {
            self.handled.entry(id).or_insert(made);
        }
        Ok(())
    }

    /// What the components show. Not signed: see the module's comment.
    fn view(&self) -> v1::SiteState {
        let mut view = v1::SiteState::default();
        let Some(signed) = &self.signed else {
            return view;
        };
        let config = self
            .pending_config
            .as_ref()
            .unwrap_or(&signed.config.config);
        view.config.config.name = config.name.clone();
        view.config.config.description = config.description.clone();
        let signed = signed.pages.iter().map(|(&id, p)| (id, (p.stamp, &p.body)));
        let mut pages: BTreeMap<_, _> = signed.collect();
        pages.extend(self.pending.iter().map(|(&id, p)| (id, (p.stamp, &p.body))));
        for (id, (stamp, body)) in pages {
            if let PageBody::Live {
                title,
                content,
                order,
            } = body
            {
                view.pages.insert(
                    id,
                    v1::Page {
                        title: title.clone(),
                        content: content.clone(),
                        updated_at: stamp,
                        signature: ed25519_dalek::Signature::from_bytes(&[0; 64]),
                        order: *order,
                    },
                );
            }
        }
        view
    }
}

/// The address, if `prefix` is one of the second format.
pub fn address(prefix: &str) -> Option<SiteId> {
    prefix.parse().ok()
}

pub fn contract_key(site: &SiteId) -> ContractKey {
    ContractKey::from_params_and_code(
        Parameters::from(site.as_bytes().to_vec()),
        ContractCode::from(CONTRACT_WASM),
    )
}

/// The site that `secret` owns. Slow: it makes the owner's keys.
pub fn site_of_secret(secret: &[u8; 32]) -> Result<SiteId, String> {
    let seed = delta_site_v2::seed_from_v1(secret);
    Ok(delta_site_v2::SiteSigner::from_seed(&seed)?.site())
}

// Known-sites records ---------------------------------------------------------

const MOVED: &str = "moved:";

/// The contract key to store in the known-sites record of `site`. For an old
/// site that moved, it holds the new address instead, because the record has no
/// other room for it and its type cannot change.
pub fn record_key(site: &KnownSite) -> Option<String> {
    match &site.moved_to {
        Some(new) => Some(format!("{MOVED}{new}")),
        None => site.contract_key.map(|key| key.encoded_contract_id()),
    }
}

/// The new address that [`record_key`] put in a record.
pub fn recorded_move(record: &v1::KnownSiteRecord) -> Option<String> {
    let new = record.contract_key_b58.as_ref()?.strip_prefix(MOVED)?;
    address(new).map(|site| site.to_string())
}

// Local state -----------------------------------------------------------------

pub fn get(prefix: &str) -> Option<Second> {
    let sites = state::SITES.read();
    sites.get(prefix)?.second.as_deref().cloned()
}

thread_local! {
    /// Sites whose latest change is not known to be in the delegate's copy, and
    /// how often that copy has been written since.
    static UNSAVED: std::cell::RefCell<BTreeMap<String, u8>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

/// Two tabs that disagree could otherwise write in turn forever.
const MAX_WRITES: u8 = 3;

/// Change a site, its view and the delegate's copy. Returns whether anything
/// changed.
///
/// The delegate's copy is read first, and [`restored`] merges it in before it
/// is written: another tab, or this one before a reload, may have put unsigned
/// edits and choices there that nothing else has. It is then read again, until
/// it is the same as what this tab has.
pub fn change(
    prefix: &str,
    f: impl FnOnce(&mut Second) -> Result<(), String>,
) -> Result<bool, String> {
    let changed = change_here(prefix, f)?;
    if changed {
        UNSAVED.with_borrow_mut(|unsaved| unsaved.insert(prefix.into(), 0));
        delegate::read_site_backup(prefix);
    }
    Ok(changed)
}

/// Write the delegate's copy, unless it is `stored` already.
fn save(prefix: &str, stored: &[u8]) {
    let Some(writes) = UNSAVED.with_borrow(|unsaved| unsaved.get(prefix).copied()) else {
        return;
    };
    let second = get(prefix).filter(|s| s.signed.is_some());
    let mut bytes = vec![];
    let written = second.map(|second| ciborium::ser::into_writer(&second, &mut bytes));
    if !matches!(written, Some(Ok(()))) || bytes == stored {
        UNSAVED.with_borrow_mut(|unsaved| unsaved.remove(prefix));
    } else if writes < MAX_WRITES {
        UNSAVED.with_borrow_mut(|unsaved| unsaved.insert(prefix.into(), writes + 1));
        delegate::store_site_backup(prefix, bytes);
        delegate::read_site_backup(prefix);
    }
}

/// Go on after the connection was lost: save, sign and publish what is left.
pub fn resume() {
    let unsaved = UNSAVED.with_borrow_mut(|unsaved| {
        unsaved.values_mut().for_each(|writes| *writes = 0);
        unsaved.keys().cloned().collect::<Vec<_>>()
    });
    unsaved.iter().for_each(|p| delegate::read_site_backup(p));
    let sites = state::SITES.peek();
    let edited = sites.values().filter(|s| {
        let second = s.second.as_ref();
        let edits = |s: &Second| !s.pending.is_empty() || s.pending_config.is_some();
        s.role == SiteRole::Owner && second.is_some_and(|s| edits(s))
    });
    let edited: Vec<String> = edited.map(|s| s.prefix.clone()).collect();
    let second = sites.values().filter(|s| s.second.is_some());
    let keys: Vec<ContractKey> = second.filter_map(|s| s.contract_key).collect();
    drop(sites);
    // The answers show what the network lacks, and it is sent then.
    keys.iter().for_each(super::get_site);
    edited.iter().for_each(|p| start_flush(p));
}

/// The delegate has no copy of this site.
pub fn no_backup(prefix: &str) {
    save(prefix, &[]);
}

/// Change a site and its view. Writes `SITES` only if something changed,
/// because every write wakes every reader.
fn change_here(
    prefix: &str,
    f: impl FnOnce(&mut Second) -> Result<(), String>,
) -> Result<bool, String> {
    let before = get(prefix).ok_or("this site is not in the list")?;
    let mut after = before.clone();
    f(&mut after)?;
    if after == before {
        return Ok(false);
    }
    let view = after.view();
    let loaded = after.signed.is_some();
    state::SITES.with_mut(|sites| {
        if let Some(site) = sites.get_mut(prefix) {
            if loaded {
                site.name = view.config.config.name.clone();
            }
            site.state = view;
            site.second = Some(Box::new(after));
        }
    });
    reselect(prefix);
    Ok(true)
}

/// Show a page if this site is open and shows none, or a link asked for one.
fn reselect(prefix: &str) {
    let current = state::CURRENT_SITE.peek().as_deref() == Some(prefix);
    if !current || *state::EDITING.peek() {
        return;
    }
    let shown = *state::CURRENT_PAGE.peek();
    let missing = shown.is_none_or(|id| {
        let sites = state::SITES.peek();
        !sites
            .get(prefix)
            .is_some_and(|s| s.state.pages.contains_key(&id))
    });
    if missing || state::PENDING_PAGE_ID.peek().is_some() {
        state::select_site(prefix);
    }
}

/// Open a site that took a moment to make, unless the user has started writing
/// something meanwhile: opening it would throw that away.
fn open_if_idle(prefix: &str) {
    if !*state::EDITING.peek() {
        state::select_site(prefix);
    }
}

/// Add a site to the list, or give one that is there the owner's role.
pub fn add_known(prefix: &str, name: &str, role: SiteRole) {
    let known = state::SITES.peek().get(prefix).map(|s| s.role.clone());
    match known {
        Some(held) if held == role || role == SiteRole::Visitor => {}
        Some(_) => {
            if let Some(site) = state::SITES.write().get_mut(prefix) {
                site.role = role;
            }
            delegate::save_known_sites();
            start_flush(prefix);
        }
        None => {
            state::clear_tombstone(prefix);
            let site = KnownSite {
                name: name.into(),
                prefix: prefix.into(),
                role,
                state: Default::default(),
                owner_pubkey: [0; 32],
                contract_key: Some(state::contract_key_from_prefix(prefix)),
                second: Some(Default::default()),
                moved_to: None,
            };
            state::SITES.write().insert(prefix.into(), site);
        }
    }
}

// Edits -----------------------------------------------------------------------

/// Show the owner's edits, then sign and publish them.
pub fn submit(prefix: &str, pages: Vec<UnsignedPage>) {
    submit_with(prefix, move |second| {
        for page in pages {
            second.pending.insert(page.id, page);
        }
    });
}

pub fn rename(prefix: &str, name: String) {
    if get(prefix).is_none_or(|s| s.signed.is_none()) {
        return state::notify("This site has not loaded yet.".into());
    }
    submit_with(prefix, move |second| {
        if let Some(signed) = &second.signed {
            let description = signed.config.config.description.clone();
            let mut config = signed.next_config(name, description);
            if let Some(pending) = &second.pending_config {
                config.version = config.version.max(pending.version + 1);
            }
            second.pending_config = Some(config);
        }
    });
}

fn submit_with(prefix: &str, f: impl FnOnce(&mut Second)) {
    let changed = change(prefix, |second| {
        f(second);
        Ok(())
    });
    match changed {
        Ok(_) => start_flush(prefix),
        Err(e) => state::notify(format!("Your change was not saved: {e}.")),
    }
}

thread_local! {
    /// Sites whose edits are being signed, and whether to try again if that
    /// fails, because something changed meanwhile.
    static FLUSHING: std::cell::RefCell<BTreeMap<String, bool>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

pub fn start_flush(prefix: &str) {
    let busy = FLUSHING.with_borrow_mut(|flushing| {
        let busy = flushing.contains_key(prefix);
        flushing.insert(prefix.into(), busy);
        busy
    });
    if busy {
        return;
    }
    let prefix = prefix.to_string();
    spawn(async move {
        let result = flush(&prefix).await;
        let again = FLUSHING.with_borrow_mut(|flushing| flushing.remove(&prefix));
        let Err(e) = result else { return };
        if again == Some(true) {
            return start_flush(&prefix);
        }
        notify_unpublished(&prefix, "Your last change to this site", &e);
    });
}

/// Say why `what` is not published yet, and whether a reload would lose it.
fn notify_unpublished(prefix: &str, what: &str, why: &str) {
    let only_here = UNSAVED.with_borrow(|unsaved| unsaved.contains_key(prefix));
    state::notify(if only_here {
        format!(
            "{what} is only in this tab: {why}. Keep the tab open: Delta tries again when it is \
             connected to your node, or when you save another change. Keep a copy of your text \
             too, because the page reloads and loses the change if your node was restarted."
        )
    } else {
        format!(
            "{what} is saved on this device but not published yet: {why}. Delta tries again when \
             you save another change or reload."
        )
    });
}

/// Sign and publish everything pending, including what is added meanwhile.
async fn flush(prefix: &str) -> Result<(), String> {
    let site = address(prefix).ok_or("not a second-format site")?;
    loop {
        let second = get(prefix).ok_or("the site was removed")?;
        let config = second.pending_config;
        let part = batches(second.pending.into_values().collect());
        let part = part.into_iter().next().unwrap_or_default();
        if config.is_none() && part.is_empty() {
            return Ok(());
        }
        let delta = sign(prefix, config, part).await?;
        change(prefix, |second| second.apply(&site, delta.clone()))?;
        publish(prefix, &site, delta).await?;
    }
}

pub async fn sign(
    prefix: &str,
    config: Option<SiteConfig>,
    pages: Vec<UnsignedPage>,
) -> Result<SiteDelta, String> {
    let site = prefix.to_string();
    transport::ask(SiteAction::SignRecords {
        site,
        config,
        pages,
    })
    .await
}

/// Send signed records, or the whole site if the network does not have it.
async fn publish(prefix: &str, site: &SiteId, delta: SiteDelta) -> Result<(), String> {
    let second = get(prefix).ok_or("the site was removed")?;
    match second.signed {
        Some(signed) if second.on_network == Some(false) => put(prefix, site, &signed).await,
        _ => {
            transport::update(
                site,
                SiteDelta {
                    owner: None,
                    ..delta
                },
            );
            Ok(())
        }
    }
}

/// Publish the whole site and wait until the network has stored it.
pub async fn put(prefix: &str, site: &SiteId, signed: &SiteState) -> Result<(), String> {
    transport::put(site, signed).await?;
    note_on_network(prefix, true);
    Ok(())
}

fn note_on_network(prefix: &str, stored: bool) {
    let new = get(prefix).is_some_and(|s| s.on_network != Some(stored));
    if new {
        if let Some(site) = state::SITES.write().get_mut(prefix) {
            if let Some(second) = &mut site.second {
                second.on_network = Some(stored);
            }
        }
        super::moving::check_new_site(prefix);
    }
}

// New and imported sites ------------------------------------------------------

pub fn create(name: String) {
    let secret: [u8; 32] = rand::random();
    spawn(async move {
        if let Err(e) = try_create(&name, &secret).await {
            state::notify(format!("The site could not be created: {e}."));
        }
    });
}

async fn try_create(name: &str, secret: &[u8; 32]) -> Result<(), String> {
    let site = add_key(KeySource::Secret(Secret::new(secret))).await?;
    let prefix = site.to_string();
    let config = SiteConfig {
        version: 1,
        name: name.into(),
        description: String::new(),
        moved_from: None,
    };
    let home = UnsignedPage {
        id: 1,
        stamp: state::now_secs(),
        body: PageBody::Live {
            title: "Home".into(),
            content: format!("# {name}\n\nWelcome to your new site.\n"),
            order: 10,
        },
    };
    let delta = sign(&prefix, Some(config), vec![home]).await?;
    let signed = SiteState::from_delta(&site, delta.clone())?;
    add_known(&prefix, name, SiteRole::Owner);
    change(&prefix, |second| {
        second.on_network = Some(false);
        second.apply(&site, delta)
    })?;
    delegate::save_known_sites();
    open_if_idle(&prefix);
    if let Err(e) = put(&prefix, &site, &signed).await {
        notify_unpublished(&prefix, name, &e);
    }
    Ok(())
}

/// Let the delegate keep a key, and return the site it belongs to.
pub async fn add_key(source: KeySource) -> Result<SiteId, String> {
    let delta = transport::ask(SiteAction::AddSiteKey(source)).await?;
    SiteId::of(&delta.owner.ok_or("the delegate sent no owner")?)
}

const OLD_ARMOR: &str = " DELTA SITE KEY-----";
const ARMOR: &str = " DELTA SITE KEY V2-----";

/// The key as text. Its first line differs from that of a first-format key, so
/// that older versions of Delta refuse it instead of misreading it.
pub fn export_key(prefix: &str, name: &str, secret: &[u8; 32]) -> String {
    let key = ed25519_dalek::SigningKey::from_bytes(secret);
    v1::SiteKeyExport {
        signing_key: secret.to_vec(),
        owner_pubkey: key.verifying_key().to_bytes().to_vec(),
        prefix: prefix.into(),
        name: name.into(),
    }
    .to_armored()
    .replace(OLD_ARMOR, ARMOR)
}

pub fn is_exported_key(token: &str) -> bool {
    token.contains(ARMOR)
}

pub fn import_key(token: &str) -> Result<(), String> {
    let export = v1::SiteKeyExport::from_armored(&token.replace(ARMOR, OLD_ARMOR))?;
    let secret: [u8; 32] = export
        .signing_key
        .as_slice()
        .try_into()
        .map_err(|_| "Invalid signing key length")?;
    let site = address(&export.prefix).ok_or("Invalid site address")?;
    spawn(async move {
        let prefix = site.to_string();
        match add_key(KeySource::Secret(Secret::new(&secret))).await {
            Ok(owned) if owned == site => {
                add_known(&prefix, &export.name, SiteRole::Owner);
                delegate::save_known_sites();
                super::get_site(&contract_key(&site));
                open_if_idle(&prefix);
            }
            Ok(_) => state::notify("This key does not belong to the site it names.".into()),
            Err(e) => state::notify(format!("The site key could not be imported: {e}.")),
        }
    });
    Ok(())
}

// Responses from the node -----------------------------------------------------

/// Handle a response about a second-format site. Gives back any other.
pub fn take_response(response: ContractResponse) -> Option<ContractResponse> {
    let id = match &response {
        ContractResponse::GetResponse { key, .. }
        | ContractResponse::PutResponse { key }
        | ContractResponse::UpdateNotification { key, .. }
        | ContractResponse::UpdateResponse { key, .. } => *key.id(),
        ContractResponse::NotFound { instance_id } => *instance_id,
        _ => return Some(response),
    };
    let Some(site) = site_at(&id) else {
        return Some(response);
    };
    let prefix = site.to_string();
    match response {
        ContractResponse::GetResponse { state, .. } => {
            let found = decode(&site, state.as_ref());
            if let Err(e) = &found {
                log(&format!(
                    "Delta: ignoring the network's copy of {prefix}: {e}"
                ));
            }
            let found = found.ok();
            transport::fetched(&id, found.clone());
            if let Some(found) = found {
                received_whole(&prefix, &site, found);
                super::operations::subscribe_to_site_by_id(&id);
            }
        }
        ContractResponse::NotFound { .. } => {
            transport::fetched(&id, None);
            note_on_network(&prefix, false);
            publish_if_missing(&prefix, site);
        }
        ContractResponse::PutResponse { .. } => {
            transport::stored(&id);
            super::operations::subscribe_to_site_by_id(&id);
        }
        ContractResponse::UpdateNotification { update, .. } => {
            let delta = match &update {
                UpdateData::State(s) | UpdateData::StateAndDelta { state: s, .. } => {
                    decode(&site, s.as_ref()).map(SiteDelta::from)
                }
                UpdateData::Delta(d) => from_reader(d.as_ref()).map_err(|e| e.to_string()),
                _ => return None,
            };
            if let Err(e) = delta.and_then(|delta| received(&prefix, &site, delta)) {
                log(&format!("Delta: ignoring an update of {prefix}: {e}"));
            }
        }
        _ => {}
    }
    None
}

fn site_at(id: &ContractInstanceId) -> Option<SiteId> {
    transport::awaited(id).or_else(|| {
        let sites = state::SITES.peek();
        let mut ours = sites.values().filter(|s| s.second.is_some());
        ours.find(|s| s.contract_key.is_some_and(|key| key.id() == id))
            .and_then(|s| address(&s.prefix))
    })
}

fn decode(site: &SiteId, bytes: &[u8]) -> Result<SiteState, String> {
    let state: SiteState = from_reader(bytes).map_err(|e| e.to_string())?;
    state.verify(site)?;
    Ok(state)
}

fn received(prefix: &str, site: &SiteId, delta: SiteDelta) -> Result<(), String> {
    if get(prefix).is_some() && change(prefix, |second| second.apply(site, delta))? {
        super::moving::check_new_site(prefix);
    }
    Ok(())
}

/// Merge the network's copy, and send it what it lacks.
fn received_whole(prefix: &str, site: &SiteId, found: SiteState) {
    let summary = found.summarize(site);
    if let Err(e) = received(prefix, site, found.into()) {
        log(&format!(
            "Delta: ignoring the network's copy of {prefix}: {e}"
        ));
        return;
    }
    note_on_network(prefix, true);
    if let Some(signed) = get(prefix).and_then(|s| s.signed) {
        let missing = signed.delta_for(site, &summary);
        if !missing.is_empty() {
            transport::update(site, missing);
        }
    }
}

/// The signed part of a delegate's copy, if it has one.
pub fn signed_copy(site: &SiteId, bytes: &[u8]) -> Option<Second> {
    let signed = from_reader::<Second, _>(bytes).ok()?.signed?;
    signed.verify(site).ok()?;
    Some(Second {
        signed: Some(signed),
        ..Default::default()
    })
}

/// Merge a delegate's copy, and publish whatever only that copy had.
pub fn restored(prefix: &str, bytes: &[u8], is_legacy: bool) {
    let (Some(site), Some(before)) = (address(prefix), get(prefix)) else {
        return;
    };
    let saved = from_reader::<Second, _>(bytes).map_err(|e| e.to_string());
    let merge = |second: &mut Second| second.restore(&site, saved?);
    let merged = if is_legacy {
        change(prefix, merge)
    } else {
        let merged = change_here(prefix, merge);
        save(prefix, bytes);
        merged
    };
    if let Err(e) = &merged {
        log(&format!("Delta: ignoring the backup of {prefix}: {e}"));
        return;
    }
    if let (Some(signed), Some(true)) = (get(prefix).and_then(|s| s.signed), before.on_network) {
        let summary = before.signed.map(|s| s.summarize(&site));
        let missing = signed.delta_for(&site, &summary.unwrap_or_default());
        if !missing.is_empty() {
            transport::update(&site, missing);
        }
    }
    publish_if_missing(prefix, site);
    let owner = state::SITES
        .peek()
        .get(prefix)
        .map(|s| s.role == SiteRole::Owner);
    if owner == Some(true) && merged == Ok(true) {
        start_flush(prefix);
    }
    super::moving::check_new_site(prefix);
}

fn publish_if_missing(prefix: &str, site: SiteId) {
    let Some(second) = get(prefix) else { return };
    if let (Some(signed), Some(false)) = (second.signed, second.on_network) {
        let prefix = prefix.to_string();
        spawn(async move {
            if let Err(e) = put(&prefix, &site, &signed).await {
                log(&format!("Delta: could not publish {prefix}: {e}"));
            }
        });
    }
}

/// A site's current state on the network, without adding it to the list.
pub async fn fetch(site: &SiteId) -> Result<Option<SiteState>, String> {
    transport::fetch(site).await
}

/// Whether a page of this number keeps it in a move.
pub fn is_carried(id: PageId) -> bool {
    id <= MAX_CARRIED_PAGE_ID
}

pub(super) fn log(msg: &str) {
    #[cfg(target_arch = "wasm32")]
    web_sys::console::log_1(&msg.into());
    #[cfg(not(target_arch = "wasm32"))]
    eprintln!("{msg}");
}

/// Run a task in the background. In native tests everything it waits for is
/// ready, so it runs to its end at once.
pub fn spawn(task: impl std::future::Future<Output = ()> + 'static) {
    #[cfg(target_arch = "wasm32")]
    wasm_bindgen_futures::spawn_local(task);
    #[cfg(not(target_arch = "wasm32"))]
    {
        use futures_util::FutureExt;
        let _ = task.now_or_never();
    }
}

#[cfg(not(test))]
pub(super) use node as transport;
#[cfg(test)]
pub(super) use tests::fake_node as transport;

/// Requests that wait for the node's answer.
#[cfg_attr(test, allow(dead_code))]
pub(super) mod node {
    use super::*;
    use delta_delegate_protocol::{SiteReply, SiteRequest};
    use freenet_stdlib::client_api::{ClientRequest, ContractRequest};
    use freenet_stdlib::prelude::*;
    use futures_channel::oneshot;
    use std::cell::{Cell, RefCell};
    use std::sync::Arc;

    type Fetching = (
        ContractInstanceId,
        SiteId,
        oneshot::Sender<Option<SiteState>>,
    );

    thread_local! {
        static NEXT_ID: Cell<u64> = const { Cell::new(1) };
        static ASKED: RefCell<BTreeMap<u64, oneshot::Sender<Result<SiteDelta, String>>>> =
            const { RefCell::new(BTreeMap::new()) };
        static FETCHING: RefCell<Vec<Fetching>> = const { RefCell::new(Vec::new()) };
        static STORING: RefCell<Vec<(ContractInstanceId, oneshot::Sender<()>)>> =
            const { RefCell::new(Vec::new()) };
    }

    pub async fn answer<T>(reply: oneshot::Receiver<T>, secs: u32) -> Result<T, String> {
        let late = || "your Freenet node did not answer in time".to_string();
        #[cfg(target_arch = "wasm32")]
        {
            use futures_util::future::{select, Either};
            let timeout = gloo_timers::future::TimeoutFuture::new(secs * 1000);
            match select(reply, timeout).await {
                Either::Left((reply, _)) => reply.map_err(|_| late()),
                Either::Right(_) => Err(late()),
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = secs;
            reply.await.map_err(|_| late())
        }
    }

    pub async fn ask(action: SiteAction) -> Result<SiteDelta, String> {
        let (tx, rx) = oneshot::channel();
        let request_id = NEXT_ID.replace(NEXT_ID.get() + 1);
        ASKED.with_borrow_mut(|asked| asked.insert(request_id, tx));
        delegate::send_site_request(&SiteRequest { request_id, action });
        let result = answer(rx, 60).await;
        ASKED.with_borrow_mut(|asked| asked.remove(&request_id));
        result?
    }

    pub fn answered(reply: SiteReply) {
        let asked = ASKED.with_borrow_mut(|asked| asked.remove(&reply.request_id));
        if let Some(tx) = asked {
            let _ = tx.send(reply.result);
        }
    }

    pub async fn fetch(site: &SiteId) -> Result<Option<SiteState>, String> {
        let (tx, rx) = oneshot::channel();
        let id = *contract_key(site).id();
        FETCHING.with_borrow_mut(|f| f.push((id, *site, tx)));
        super::super::operations::get_site_by_id(&id);
        let result = answer(rx, 90).await;
        FETCHING.with_borrow_mut(|f| f.retain(|(_, _, tx)| !tx.is_canceled()));
        result
    }

    pub fn awaited(id: &ContractInstanceId) -> Option<SiteId> {
        FETCHING.with_borrow(|f| f.iter().find(|(i, ..)| i == id).map(|(_, site, _)| *site))
    }

    pub fn fetched(id: &ContractInstanceId, found: Option<SiteState>) {
        let done: Vec<Fetching> =
            FETCHING.with_borrow_mut(|f| f.extract_if(.., |(i, ..)| i == id).collect());
        for (_, _, tx) in done {
            let _ = tx.send(found.clone());
        }
    }

    pub async fn put(site: &SiteId, signed: &SiteState) -> Result<(), String> {
        let (tx, rx) = oneshot::channel();
        STORING.with_borrow_mut(|s| s.push((*contract_key(site).id(), tx)));
        let params = site.as_bytes().to_vec();
        let mut state = vec![];
        ciborium::ser::into_writer(signed, &mut state).map_err(|e| e.to_string())?;
        super::super::operations::send(move |api| {
            Box::pin(async move {
                let contract = WrappedContract::new(
                    Arc::new(ContractCode::from(CONTRACT_WASM)),
                    Parameters::from(params),
                );
                let request = ContractRequest::Put {
                    contract: ContractContainer::from(ContractWasmAPIVersion::V1(contract)),
                    state: WrappedState::new(state),
                    related_contracts: Default::default(),
                    subscribe: true,
                    blocking_subscribe: false,
                };
                api.send(ClientRequest::ContractOp(request)).await
            })
        });
        let result = answer(rx, 120).await;
        STORING.with_borrow_mut(|s| s.retain(|(_, tx)| !tx.is_canceled()));
        result
    }

    pub fn stored(id: &ContractInstanceId) {
        let done: Vec<_> =
            STORING.with_borrow_mut(|s| s.extract_if(.., |(i, _)| i == id).collect());
        for (_, tx) in done {
            let _ = tx.send(());
        }
    }

    pub fn update(site: &SiteId, delta: SiteDelta) {
        let key = contract_key(site);
        let mut bytes = vec![];
        if ciborium::ser::into_writer(&delta, &mut bytes).is_err() {
            return;
        }
        super::super::operations::send(move |api| {
            Box::pin(async move {
                let data = UpdateData::Delta(StateDelta::from(bytes));
                api.send(ClientRequest::ContractOp(ContractRequest::Update {
                    key,
                    data,
                }))
                .await
            })
        });
    }

    pub async fn pause() {
        #[cfg(target_arch = "wasm32")]
        gloo_timers::future::TimeoutFuture::new(250).await;
    }
}

#[cfg(test)]
#[path = "second_format_tests.rs"]
pub(super) mod tests;
