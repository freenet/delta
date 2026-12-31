//! Moving a site to its new, longer address, and following sites that moved.
//!
//! The old site's page 0 points to the new address, and the new site names the
//! old owner's key. Delta follows only if both agree, and then remembers the
//! new address in `KnownSite::moved_to` for good.

use super::second_format::{self as second, address, fetch, get, spawn, transport};
use super::{delegate, operations};
use crate::state::{self, SiteRole};
use delta_core as v1;
use delta_delegate_protocol::{batches, KeySource};
use delta_site_v2::{
    move_confirmed, moved_to, plan_move, pointer_text, PageBody, PageId, SiteDelta, SiteId,
    SiteState, UnsignedPage, MAX_PAGE_ID, POINTER_PAGE_ID,
};
use dioxus::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

// The owner's move ------------------------------------------------------------

/// What the owner sees before moving.
#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    /// The copy of the old site to move.
    pub own: v1::SiteState,
    pub left_out: usize,
    /// Whether the old site can still point to the new one.
    pub can_point: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MoveStep {
    Preparing,
    Preview(Box<Preview>),
    Working(String),
    /// The new address.
    Done(String),
    Failed(String),
}

/// The move that the dialog shows, with the old site's address.
pub static MOVE: GlobalSignal<Option<(String, MoveStep)>> = GlobalSignal::new(|| None);

fn show(old: &str, step: MoveStep) {
    *MOVE.write() = Some((old.into(), step));
}

/// Whether to offer the owner of this first-format site to move it.
pub fn can_move(site: &state::KnownSite) -> bool {
    site.role == SiteRole::Owner
        && site.second.is_none()
        && site.moved_to.is_none()
        && site.state != v1::SiteState::default()
}

/// The old site of a move that this device started and did not finish, if
/// `site` is the old or the new site of it.
pub fn unfinished_move(site: &state::KnownSite) -> Option<String> {
    if site.role != SiteRole::Owner {
        return None;
    }
    let from = |new: &state::KnownSite| {
        let signed = new.second.as_ref()?.signed.as_ref()?;
        signed.config.config.moved_from
    };
    let sites = state::SITES.read();
    if site.second.is_some() {
        let from = from(site)?;
        let old = sites
            .values()
            .find(|s| can_move(s) && s.state.owner.to_bytes() == from);
        return old.map(|s| s.prefix.clone());
    }
    let key = Some(site.state.owner.to_bytes());
    let started = |s: &state::KnownSite| s.role == SiteRole::Owner && from(s) == key;
    (can_move(site) && sites.values().any(started)).then(|| site.prefix.clone())
}

/// Open the dialog and work out what a move would do.
pub fn prepare_move(old: String) {
    show(&old, MoveStep::Preparing);
    spawn(async move {
        let step = match preview(&old).await {
            Ok(preview) => MoveStep::Preview(Box::new(preview)),
            Err(e) => MoveStep::Failed(e),
        };
        show(&old, step);
    });
}

async fn preview(old: &str) -> Result<Preview, String> {
    let shown = old_state(old)?;
    let params = v1::SiteParameters::from_owner(&shown.owner);
    shown.verify(&params).map_err(|_| {
        "Your last change to this site is still being saved. Try again in a moment."
    })?;
    // Start from this device's own copy, and add what is newer elsewhere.
    let own = delegate::fetch_site_backup(old)
        .await
        .map_err(|_| "Your Freenet node did not answer. Try again in a moment.")?;
    let own = own.filter(|own| own.verify(&params).is_ok());
    if own.as_ref().is_some_and(|own| own.owner != shown.owner) {
        return Err("The loaded site does not match the copy on this device.".into());
    }
    let mut own = own.unwrap_or_else(|| shown.clone());
    operations::reconcile_into(&mut own, &shown);
    let plan = plan_move(&own)?;
    Ok(Preview {
        left_out: plan.left_out.len(),
        can_point: !own.deleted_pages.contains_key(&POINTER_PAGE_ID),
        own,
    })
}

fn old_state(old: &str) -> Result<v1::SiteState, String> {
    let sites = state::SITES.peek();
    let site = sites.get(old).filter(|s| s.second.is_none());
    let state = site.map(|s| s.state.clone());
    state
        .filter(|s| *s != v1::SiteState::default())
        .ok_or_else(|| "This site has not loaded yet.".into())
}

/// Move the site as shown in the preview. Doing it again, on this or another
/// device, finishes a move that was interrupted and brings over late changes.
pub fn start_move(old: String, own: v1::SiteState) {
    show(&old, MoveStep::Working("Preparing the new address".into()));
    spawn(async move {
        let step = match run_move(&old, &own).await {
            Ok(site) => MoveStep::Done(site.to_string()),
            Err(e) => MoveStep::Failed(format!(
                "The move stopped: {e}. Nothing is lost, and you can continue it at any time."
            )),
        };
        show(&old, step);
    });
}

/// The key that owns this copy of the old site.
fn old_key(old: &str, copy: &v1::SiteState) -> KeySource {
    KeySource::OldSite {
        address: old.into(),
        owner: copy.owner.to_bytes(),
    }
}

async fn run_move(old: &str, own: &v1::SiteState) -> Result<SiteId, String> {
    let working = |text: String| show(old, MoveStep::Working(text));
    let plan = plan_move(own)?;
    let site = second::add_key(old_key(old, own)).await?;
    let new = site.to_string();

    // Another device may have moved it already. If the node cannot tell us, the
    // contract still merges what we publish with what is there.
    let mut have = get(&new).unwrap_or_default();
    if have.on_network != Some(true) {
        if let Ok(Some(found)) = fetch(&site).await {
            have.apply(&site, found.into())?;
        }
    }
    let version = have.signed.as_ref().map(|s| s.config.config.version);
    let mut config = Some(plan.config).filter(|c| Some(c.version) > version);
    let pages: Vec<_> = plan.pages.into_iter().filter(|p| have.lacks(p)).collect();
    let total = pages.len();
    let mut done = 0;
    let mut parts = batches(pages);
    if parts.is_empty() && config.is_some() {
        parts.push(vec![]);
    }
    let mut signed = SiteDelta::default();
    for part in parts {
        working(format!("Signing pages: {done} of {total} done"));
        done += part.len();
        let delta = second::sign(&new, config.take(), part).await?;
        signed.owner = delta.owner;
        signed.config = signed.config.or(delta.config);
        signed.pages.extend(delta.pages);
    }
    if signed.owner.is_some() {
        have.apply(&site, signed)?;
    }
    let state = have.signed.ok_or("the new site is empty")?;

    // Once the delegate has stored this, a reload can continue from here. Before
    // that, the move starts over and makes the same new site.
    second::add_known(&new, &state.config.config.name, SiteRole::Owner);
    second::change(&new, |second| second.apply(&site, state.clone().into()))?;
    delegate::save_known_sites();
    working("Publishing the site at its new address".into());
    let state = get(&new).and_then(|s| s.signed).unwrap_or(state);
    second::put(&new, &site, &state).await?;

    if own.deleted_pages.contains_key(&POINTER_PAGE_ID) {
        remember_move(old, &new);
        return Ok(site);
    }
    working("Pointing the old address to the new one".into());
    if moved_to(&old_state(old)?) != Some(site) {
        publish_pointer(old, &site);
    }
    check_old_site(old);
    // The delegate's signature arrives on its own path, which records the move.
    for _ in 0..120 {
        if recorded_move(old).as_deref() == Some(new.as_str()) {
            return Ok(site);
        }
        transport::pause().await;
    }
    Err("your Freenet node did not sign the pointer to the new address".into())
}

fn publish_pointer(old: &str, new: &SiteId) {
    let key = state::SITES.peek().get(old).and_then(|s| s.contract_key);
    if let Some(key) = key {
        let (title, content) = pointer_text(new);
        let stamp = state::next_page_updated_at(old, POINTER_PAGE_ID);
        delegate::request_sign_page(old, key, POINTER_PAGE_ID, title, content, stamp, 0);
    }
}

// Following a move ------------------------------------------------------------

fn recorded_move(old: &str) -> Option<String> {
    state::SITES.peek().get(old)?.moved_to.clone()
}

fn remember_move(old: &str, new: &str) {
    if recorded_move(old).as_deref() != Some(new) {
        if let Some(site) = state::SITES.write().get_mut(old) {
            site.moved_to = Some(new.into());
        }
        delegate::save_known_sites();
    }
    refresh_leftovers(new);
    let open = state::CURRENT_SITE.peek().as_deref() == Some(old);
    if open && !*state::EDITING.peek() {
        let page = *state::CURRENT_PAGE.peek();
        if page.is_some_and(|id| id != POINTER_PAGE_ID) && state::PENDING_PAGE_ID.peek().is_none() {
            *state::PENDING_PAGE_ID.write() = page;
        }
        state::select_site(old);
    }
}

thread_local! {
    /// Old sites being followed, and whether to look at them again afterwards.
    static FOLLOWING: std::cell::RefCell<BTreeMap<String, bool>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
    /// Old sites of this owner with an address that their key does not give.
    static REFUSED: std::cell::RefCell<BTreeSet<(String, String)>> =
        const { std::cell::RefCell::new(BTreeSet::new()) };
    /// Later pointers to other addresses that the user has been told about.
    static WARNED: std::cell::RefCell<BTreeSet<(String, String)>> =
        const { std::cell::RefCell::new(BTreeSet::new()) };
}

pub fn is_refused(old: &str, new: &str) -> bool {
    REFUSED.with_borrow(|refused| refused.contains(&(old.into(), new.into())))
}

/// For an owner, a recorded move is settled once the new site is theirs too.
/// Until then every check tries again, because the key may arrive later.
fn is_settled(new: &str, owner: bool) -> bool {
    let owned = |s: &state::KnownSite| s.role == SiteRole::Owner;
    !owner
        || state::SITES.peek().get(new).is_some_and(owned)
        || state::REMOVED_PREFIXES.peek().iter().any(|p| p == new)
}

/// Call when the delegate has stored a key: it may settle a move.
pub fn check_owned_sites() {
    let sites = state::SITES.peek();
    let owned = sites
        .values()
        .filter(|s| s.role == SiteRole::Owner && s.second.is_none());
    let owned: Vec<String> = owned.map(|s| s.prefix.clone()).collect();
    drop(sites);
    for old in owned {
        let new = recorded_move(&old);
        if new.is_none_or(|new| !is_settled(&new, true)) {
            check_old_site(&old);
        }
    }
}

#[cfg(test)]
pub fn forget_tab() {
    FOLLOWING.take();
    REFUSED.take();
    WARNED.take();
}

/// Call when a first-format site changed: it may have moved.
pub fn check_old_site(old: &str) {
    let (state, known, owner) = {
        let sites = state::SITES.peek();
        let Some(site) = sites.get(old).filter(|s| s.second.is_none()) else {
            return;
        };
        let owner = site.role == SiteRole::Owner;
        (site.state.clone(), site.moved_to.clone(), owner)
    };
    // The state in `SITES` is not always verified.
    let pointer = moved_to(&state);
    let params = v1::SiteParameters { prefix: old.into() };
    if (known.is_none() && pointer.is_none()) || state.verify(&params).is_err() {
        return;
    }
    if !known.as_ref().is_some_and(|new| is_settled(new, owner)) {
        return start_following(old, state, pointer, owner);
    }
    match (known, pointer) {
        (None, _) => {}
        (Some(known), Some(new)) if known != new.to_string() => {
            if WARNED.with_borrow_mut(|warned| warned.insert((old.into(), new.to_string()))) {
                state::notify(format!(
                    "The site {old} now says that it moved to {new}, but Delta knows that it moved \
                     to {known}. Someone else may have its old key. Delta keeps using {known}."
                ));
            }
        }
        (Some(new), pointer) => {
            // The owner's pointer got lost on its way to the network.
            let deleted = state.deleted_pages.contains_key(&POINTER_PAGE_ID);
            let stored = get(&new).is_some_and(|s| s.on_network == Some(true));
            if let (None, true, false, true) = (pointer, owner, deleted, stored) {
                if let Some(new) = address(&new) {
                    publish_pointer(old, &new);
                }
            }
            refresh_leftovers(&new);
        }
    }
}

/// Call when a second-format site changed.
pub fn check_new_site(new: &str) {
    refresh_leftovers(new);
    let old: Vec<String> = {
        let sites = state::SITES.peek();
        let from = sites
            .values()
            .filter(|s| s.moved_to.as_deref() == Some(new));
        from.map(|s| s.prefix.clone()).collect()
    };
    old.iter().for_each(|old| check_old_site(old));
}

fn start_following(old: &str, state: v1::SiteState, pointer: Option<SiteId>, owner: bool) {
    let busy = FOLLOWING.with_borrow_mut(|f| {
        let busy = f.contains_key(old);
        f.insert(old.into(), busy);
        busy
    });
    if busy {
        return;
    }
    let old = old.to_string();
    spawn(async move {
        if let Err(e) = follow(&old, state, pointer, owner).await {
            state::notify(e);
        }
        // The key or the owner's role may have arrived meanwhile.
        if FOLLOWING.with_borrow_mut(|f| f.remove(&old)) == Some(true) {
            check_old_site(&old);
        }
    });
}

async fn follow(
    old: &str,
    old_state: v1::SiteState,
    pointer: Option<SiteId>,
    owner: bool,
) -> Result<(), String> {
    let (new, role) = if owner {
        // The owner's key gives the only address that the owner can move to.
        let mine = match second::add_key(old_key(old, &old_state)).await {
            Ok(mine) => mine,
            Err(e) => {
                second::log(&format!("Delta: {old} is not followed yet: {e}"));
                return Ok(());
            }
        };
        if pointer != Some(mine) && recorded_move(old) != Some(mine.to_string()) {
            return refuse(old, pointer);
        }
        (mine, SiteRole::Owner)
    } else if let Some(new) = pointer {
        (new, SiteRole::Visitor)
    } else {
        return Ok(());
    };
    let prefix = new.to_string();
    let have = get(&prefix).and_then(|s| s.signed);
    let state: SiteState = match have {
        Some(state) => state,
        None => match fetch(&new).await {
            Ok(Some(state)) => state,
            // Until it loads, the old site shows where the new one is.
            _ => return Ok(()),
        },
    };
    if pointer == Some(new) && !move_confirmed(&old_state, &state) {
        return Err(format!(
            "The site {old} says that it moved to {new}, but the site there does not confirm \
             it. Delta stays at the old address."
        ));
    }
    let known = state::SITES.peek().contains_key(&prefix);
    second::add_known(&prefix, &state.config.config.name, role);
    second::change(&prefix, |second| second.apply(&new, state.into()))?;
    if !known {
        // Also subscribes.
        super::get_site(&second::contract_key(&new));
    }
    remember_move(old, &prefix);
    Ok(())
}

/// Stay at the old address, although it names a new one, and say so once.
fn refuse(old: &str, pointer: Option<SiteId>) -> Result<(), String> {
    let recorded = recorded_move(old);
    let named = [pointer.map(|new| new.to_string()), recorded.clone()];
    let mut news = false;
    for new in named.into_iter().flatten() {
        news |= REFUSED.with_borrow_mut(|refused| refused.insert((old.into(), new)));
    }
    if recorded.is_some() {
        if let Some(site) = state::SITES.write().get_mut(old) {
            site.moved_to = None;
        }
        delegate::save_known_sites();
    }
    if !news {
        return Ok(());
    }
    Err(format!(
        "The site {old} names a new address that your key does not give. Delta stays at the old \
         address, and you can still move the site yourself."
    ))
}

// What a move left behind -----------------------------------------------------

/// What the old site has and the new one does not.
#[derive(Clone, Debug, PartialEq)]
pub struct Leftovers {
    pub old: String,
    /// Pages that a move leaves out. The owner sees them and chooses.
    pub left_out: Vec<(PageId, v1::Page)>,
    /// Changes made at the old address after the move.
    pub late: Vec<UnsignedPage>,
}

/// By new address, for sites of this device's user.
pub static LEFTOVERS: GlobalSignal<BTreeMap<String, Leftovers>> = GlobalSignal::new(BTreeMap::new);

fn refresh_leftovers(new: &str) {
    let found = find_leftovers(new);
    if LEFTOVERS.peek().get(new) != found.as_ref() {
        LEFTOVERS.with_mut(|all| match found {
            Some(found) => all.insert(new.into(), found),
            None => all.remove(new),
        });
    }
}

fn find_leftovers(new: &str) -> Option<Leftovers> {
    let sites = state::SITES.peek();
    let site = sites.get(new).filter(|s| s.role == SiteRole::Owner)?;
    let second = site.second.as_ref()?;
    let from = second.signed.as_ref()?.config.config.moved_from?;
    let old = sites.values().find(|s| {
        let here = s.moved_to.as_deref() == Some(new);
        here && s.state.owner.to_bytes() == from
    })?;
    let plan = plan_move(&old.state).ok()?;
    let left_out = plan.left_out.into_iter();
    let found = Leftovers {
        old: old.prefix.clone(),
        left_out: left_out
            .filter(|id| !second.handled.contains_key(id))
            .filter_map(|id| Some((id, old.state.pages.get(&id)?.clone())))
            .collect(),
        late: plan.pages.into_iter().filter(|p| second.lacks(p)).collect(),
    };
    (!found.left_out.is_empty() || !found.late.is_empty()).then_some(found)
}

/// The number for a new page. In a site that moved it is never one that a page
/// of the old site had, so that a link always means the same page.
pub fn next_page_id(new: &str) -> Result<PageId, String> {
    let sites = state::SITES.peek();
    let second = sites.get(new).and_then(|s| s.second.as_ref());
    let second = second.filter(|s| s.signed.is_some());
    let second = second.ok_or("This site has not loaded yet.")?;
    let all_used = "This site has used all its page numbers.";
    let taken = |id: &PageId| {
        let mut old = sites
            .values()
            .filter(|s| s.moved_to.as_deref() == Some(new));
        second.handled.contains_key(id) || old.any(|s| s.state.pages.contains_key(id))
    };
    let mut id = second.next_page_id().ok_or(all_used)?;
    while taken(&id) {
        id += 1;
    }
    (id <= MAX_PAGE_ID).then_some(id).ok_or(all_used.into())
}

/// Add a page that the move left out as a new page, or leave it out for good.
pub fn decide_left_out(new: &str, id: PageId, add: bool) {
    let found = LEFTOVERS.peek().get(new).cloned();
    let page = found.and_then(|l| l.left_out.into_iter().find(|(i, _)| *i == id));
    let Some((_, page)) = page else {
        return;
    };
    let made = match add.then(|| next_page_id(new)).transpose() {
        Ok(made) => made,
        Err(e) => return state::notify(e),
    };
    let handled = second::change(new, |second| {
        second.handled.insert(id, made);
        Ok(())
    });
    if let Err(e) = handled {
        state::notify(format!("Your choice was not saved: {e}."));
        return;
    }
    if let Some(made) = made {
        let numbers = get(new).map(|s| s.handled).unwrap_or_default();
        let content = rewrite_links(&page.content, &numbers, &BTreeMap::new());
        let mut pages = vec![UnsignedPage {
            id: made,
            stamp: state::now_secs(),
            body: PageBody::Live {
                title: page.title,
                content: content.unwrap_or(page.content),
                order: page.order,
            },
        }];
        pages.extend(changed_links(new, &numbers));
        second::submit(new, pages);
    }
    refresh_leftovers(new);
}

// Links -----------------------------------------------------------------------

/// New numbers of pages that could not keep theirs.
pub type Renumbered = BTreeMap<PageId, Option<PageId>>;

/// Every known move: old address to new address, and pages renumbered there.
pub fn moves() -> BTreeMap<String, (String, Renumbered)> {
    let sites = state::SITES.read();
    let moved = sites.values().filter_map(|site| {
        let new = site.moved_to.clone()?;
        let second = sites.get(&new).and_then(|s| s.second.as_ref());
        let numbers = second.map(|s| s.handled.clone()).unwrap_or_default();
        Some((site.prefix.clone(), (new, numbers)))
    });
    moved.collect()
}

/// The pages of a second-format site that link to a renumbered page of it.
fn changed_links(prefix: &str, numbers: &Renumbered) -> Vec<UnsignedPage> {
    let sites = state::SITES.peek();
    let Some(site) = sites.get(prefix) else {
        return vec![];
    };
    let pages = site.state.pages.iter().filter_map(|(&id, page)| {
        Some(UnsignedPage {
            id,
            stamp: state::now_secs().max(page.updated_at + 1),
            body: PageBody::Live {
                title: page.title.clone(),
                content: rewrite_links(&page.content, numbers, &BTreeMap::new())?,
                order: page.order,
            },
        })
    });
    pages.collect()
}

/// Pages of the site that link to a Delta site that has moved.
pub fn pages_with_old_links(site: &state::KnownSite) -> Vec<PageId> {
    let moves = moves();
    if site.role != SiteRole::Owner || moves.is_empty() {
        return vec![];
    }
    let pages = site.state.pages.iter();
    pages
        .filter(|(_, page)| rewrite_links(&page.content, &Renumbered::new(), &moves).is_some())
        .map(|(&id, _)| id)
        .collect()
}

/// Change those links to the new addresses.
pub fn update_old_links(prefix: &str) {
    let moves = moves();
    let site = state::SITES.peek().get(prefix).cloned();
    let Some((site, key)) = site.and_then(|s| s.contract_key.map(|key| (s, key))) else {
        return;
    };
    for id in pages_with_old_links(&site) {
        let page = &site.state.pages[&id];
        let Some(content) = rewrite_links(&page.content, &Renumbered::new(), &moves) else {
            continue;
        };
        let stamp = state::next_page_updated_at(prefix, id);
        state::SITES.with_mut(|sites| {
            let page = sites
                .get_mut(prefix)
                .and_then(|s| s.state.pages.get_mut(&id));
            if let Some(page) = page {
                page.content = content.clone();
                page.updated_at = stamp;
            }
        });
        let title = page.title.clone();
        delegate::request_sign_page(prefix, key, id, title, content, stamp, page.order);
    }
}

/// Rewrite `[[id]]` links to pages in `own`, and `#address/id/title` links to
/// sites in `moves`. Returns `None` if nothing changes.
pub fn rewrite_links(
    content: &str,
    own: &Renumbered,
    moves: &BTreeMap<String, (String, Renumbered)>,
) -> Option<String> {
    let mut out = String::with_capacity(content.len());
    let mut rest = content;
    let mut changed = false;
    while let Some(at) = rest.find(['#', '[']) {
        out.push_str(&rest[..=at]);
        let page_link = rest[at..].starts_with("[[");
        let site_link = rest[at..].starts_with('#');
        rest = &rest[at + 1..];
        if page_link {
            out.push('[');
            rest = &rest[1..];
            let id = digits(rest);
            let ends = rest[id.len()..].starts_with("]]") || rest[id.len()..].starts_with('|');
            let new = id.parse().ok().and_then(|id: PageId| *own.get(&id)?);
            if let (Some(new), true) = (new, ends) {
                out.push_str(&new.to_string());
                rest = &rest[id.len()..];
                changed = true;
            }
            continue;
        }
        if !site_link {
            continue;
        }
        let hash = rest.strip_prefix('/').unwrap_or(rest);
        let end = hash.find(|c: char| !c.is_ascii_alphanumeric());
        let (prefix, after) = hash.split_at(end.unwrap_or(hash.len()));
        let Some((new, numbers)) = moves.get(prefix) else {
            continue;
        };
        out.push_str(new);
        rest = after;
        changed = true;
        let id = digits(after.strip_prefix('/').unwrap_or_default());
        if let Ok(number) = id.parse::<PageId>() {
            if let Some(Some(number)) = numbers.get(&number) {
                out.push_str(&format!("/{number}"));
                rest = &after[1 + id.len()..];
            } else if !second::is_carried(number) {
                // That page is not at the new address, so link to the site.
                let end = after.find(|c: char| c.is_whitespace() || ")]>\"'".contains(c));
                rest = &after[end.unwrap_or(after.len())..];
            }
        }
    }
    out.push_str(rest);
    changed.then_some(out)
}

fn digits(s: &str) -> &str {
    let end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    &s[..end]
}
