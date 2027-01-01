use super::super::delegate;
use super::super::delegate_migration::correlation::{ERR_NO_SIGNING_KEY, ERR_NO_SIGNING_KEY_V1_V5};
use super::super::delegate_migration::{
    delta_delegate_lineage, run_delegate_migration, wasm_transport, MigrationMarkerStore, TellDone,
};
use super::super::delegate_migration_differential::{self as diff, block_on, prefix_of_seed, site};
use super::*;
use dioxus::prelude::*;
use freenet_stdlib::prelude::{ApplicationMessage, OutboundDelegateMsg};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

const NOW: u32 = 12;

/// A node with the delegates V1 to V13, which answer as the real ones do.
#[derive(Clone, Default)]
struct Node {
    delegates: RefCell<BTreeMap<u32, Delegate>>,
    /// Requests that are still answered. Then the page is closed.
    answers: Cell<Option<usize>>,
    /// The request at which the page is closed is still carried out.
    last_is_done: bool,
    asked: Cell<usize>,
}

#[derive(Clone, Default, Debug)]
struct Delegate {
    single: Option<[u8; 32]>,
    slots: BTreeMap<String, [u8; 32]>,
    sites: Vec<KnownSiteRecord>,
    read_only: bool,
}

fn key_of(generation: u32) -> DelegateKey {
    DelegateKey::new(
        [generation as u8; 32],
        CodeHash::new([generation as u8; 32]),
    )
}

fn entry(generation: u32) -> DelegateLineageEntry {
    DelegateLineageEntry {
        generation,
        code_hash: [generation as u8; 32],
        delegate_key: [generation as u8; 32],
        irregular_key: false,
        note: "",
    }
}

fn seed(tag: u8) -> [u8; 32] {
    [tag; 32]
}

impl Delegate {
    /// `None` for a request that this generation does not know.
    fn answer(&mut self, generation: u32, request: DelegateRequest) -> Option<DelegateResponse> {
        let can = PredecessorCapabilities::of_generation(generation);
        let none = if generation < 5 {
            ERR_NO_SIGNING_KEY_V1_V5
        } else {
            ERR_NO_SIGNING_KEY
        };
        let give = |key: Option<&[u8; 32]>| match key {
            Some(key) => DelegateResponse::SigningKey(key.to_vec()),
            None => DelegateResponse::Error(none.into()),
        };
        Some(match request {
            DelegateRequest::GetPublicKey => match self.single {
                Some(key) => {
                    DelegateResponse::PublicKey(SigningKey::from_bytes(&key).verifying_key())
                }
                None => DelegateResponse::Error(none.into()),
            },
            DelegateRequest::GetSigningKey if can.signing_key => give(self.single.as_ref()),
            DelegateRequest::GetSigningKeyForPrefix { prefix } if can.per_prefix_key => {
                give(self.slots.get(&prefix).or(self.single.as_ref()))
            }
            DelegateRequest::GetKnownSites if can.known_sites => {
                DelegateResponse::KnownSites(self.sites.clone())
            }
            DelegateRequest::StoreSigningKey { key_bytes, prefix } => {
                let key = key_bytes.try_into().unwrap();
                match prefix.filter(|_| generation >= 5) {
                    _ if self.read_only => {}
                    Some(site) => drop(self.slots.insert(site, key)),
                    None => self.single = Some(key),
                }
                DelegateResponse::KeyStored
            }
            DelegateRequest::StoreKnownSites { sites } if can.known_sites => {
                self.sites = sites;
                DelegateResponse::SitesStored
            }
            _ => return None,
        })
    }

    fn keys(&self) -> BTreeSet<[u8; 32]> {
        let all = self.slots.values().chain(&self.single);
        all.copied().filter(|k| *k != BLANK_KEY).collect()
    }
}

impl DeltaDelegateChannel for Node {
    type Error = &'static str;

    async fn request(
        &self,
        target: &DelegateKey,
        request: DelegateRequest,
    ) -> Result<Option<DelegateResponse>, Self::Error> {
        self.asked.set(self.asked.get() + 1);
        let closed = match self.answers.get() {
            Some(0) => return Err("closed"),
            Some(n) => {
                self.answers.set(Some(n - 1));
                n == 1
            }
            None => false,
        };
        if closed && !self.last_is_done {
            return Err("closed");
        }
        let generation = u32::from(target.bytes()[0]);
        let mut delegates = self.delegates.borrow_mut();
        let delegate = delegates.entry(generation).or_default();
        let answer = delegate.answer(generation, request.clone());
        assert!(answer.is_some(), "V{} got {request:?}", generation + 1);
        if closed {
            return Err("closed");
        }
        Ok(answer)
    }
}

impl Node {
    fn with(delegates: impl IntoIterator<Item = (u32, Delegate)>) -> Self {
        Self {
            delegates: RefCell::new(delegates.into_iter().collect()),
            ..Default::default()
        }
    }

    fn clear(&self) -> Vec<String> {
        let installed: Vec<_> = self.delegates.borrow().keys().copied().collect();
        let earlier: Vec<_> = installed.into_iter().filter(|g| *g != NOW).collect();
        let earlier: Vec<_> = earlier.into_iter().map(entry).collect();
        block_on(clear_old_copies(self, &key_of(NOW), &earlier, None, &[]))
    }

    fn of(&self, generation: u32) -> Delegate {
        self.delegates.borrow()[&generation].clone()
    }
}

/// A delegate with the keys of the sites `tags`, each in its own slot.
fn with_sites(tags: &[u8]) -> Delegate {
    Delegate {
        slots: tags
            .iter()
            .map(|t| (prefix_of_seed(*t), seed(*t)))
            .collect(),
        sites: tags
            .iter()
            .map(|t| site(&prefix_of_seed(*t), "s"))
            .collect(),
        ..Default::default()
    }
}

/// The address of the second-format site with the key `seed(5)`.
fn second_site() -> String {
    let site = super::super::second_format::site_of_secret(&seed(5));
    site.unwrap().to_string()
}

/// What a user can have who was there from the first version on. The current
/// delegate has the site list, but not every key yet. Site 5 is there only if
/// `second`, because making the keys of the second format is slow.
fn long_time_user(second: bool) -> Node {
    let single = |tag| Delegate {
        single: Some(seed(tag)),
        sites: vec![site(&prefix_of_seed(tag), "s")],
        ..Default::default()
    };
    let mut first = single(1);
    first.sites.clear();
    let mut mixed = with_sites(&[1, 2, 3]);
    mixed.single = Some(seed(1));
    // Site 4 was removed from the list. Its key stayed.
    let removed = KnownSiteRecord::tombstone(prefix_of_seed(4));
    let mut last = with_sites(&[1, 2, 3, 4]);
    last.sites[3] = removed.clone();
    if second {
        last.slots.insert(second_site(), seed(5));
        last.sites.push(site(&second_site(), "s"));
    }
    let now = Delegate {
        sites: last.sites.clone(),
        ..with_sites(&[1])
    };
    Node::with([
        (0, first),
        (2, single(1)),
        (3, single(1)),
        (4, single(2)),
        (5, with_sites(&[1, 2])),
        (7, mixed),
        (11, last),
        (NOW, now),
    ])
}

fn assert_moved(node: &Node, what: &str) {
    let now = node.of(NOW);
    for tag in 1..=4 {
        let held = now.slots.get(&prefix_of_seed(tag));
        assert_eq!(held, Some(&seed(tag)), "{what}: site {tag}");
    }
    assert!(now.sites.len() >= 4, "{what}");
    for (generation, delegate) in node.delegates.borrow().iter() {
        if *generation != NOW {
            assert!(delegate.keys().is_empty(), "{what}: V{}", generation + 1);
            assert!(delegate.sites.is_empty(), "{what}: V{}", generation + 1);
        }
    }
}

#[test]
fn every_key_and_list_is_cleared_once_the_current_delegate_has_it() {
    let node = long_time_user(true);
    // V6 cannot hand out site 2's key, and comes before V12, which can.
    let left = node.clear();
    assert!(left.iter().all(|l| l.starts_with("V6: ")), "{left:?}");
    assert_eq!(node.clear(), Vec::<String>::new());
    assert_moved(&node, "cleared");
    assert_eq!(node.of(NOW).slots.get(&second_site()), Some(&seed(5)));
}

#[test]
fn a_page_closed_at_any_point_loses_nothing() {
    let whole = long_time_user(false);
    whole.clear();
    let steps = whole.asked.get();
    assert!(steps > 50);
    for last_is_done in [false, true] {
        for answers in 0..=steps {
            let mut node = long_time_user(false);
            node.last_is_done = last_is_done;
            node.answers.set(Some(answers));
            node.clear();
            let delegates = node.delegates.borrow().clone();
            let held: BTreeSet<_> = delegates.values().flat_map(Delegate::keys).collect();
            assert_eq!(held, (1..=4).map(seed).collect(), "closed after {answers}");
            // No later page load can tell where the last one stopped.
            node.answers.set(None);
            node.clear();
            node.clear();
            assert_moved(&node, &format!("closed after {answers}"));
        }
    }
}

#[test]
fn what_the_current_delegate_cannot_get_stays() {
    // V1 cannot hand out its key, and V7 not that of a site.
    let first = Delegate {
        single: Some(seed(1)),
        ..Default::default()
    };
    let now = with_sites(&[]);
    let node = Node::with([(0, first), (6, with_sites(&[2])), (NOW, now)]);
    assert_eq!(node.clear().len(), 2);
    assert_eq!(node.of(0).keys(), [seed(1)].into());
    assert_eq!(node.of(6).keys(), [seed(2)].into());
    assert_eq!(node.of(6).sites.len(), 1);
}

#[test]
fn nothing_is_cleared_if_the_current_delegate_does_not_keep_it() {
    let now = Delegate {
        read_only: true,
        ..with_sites(&[])
    };
    let mut old = with_sites(&[1, 2]);
    old.single = Some(seed(3));
    let node = Node::with([(11, old.clone()), (NOW, now)]);
    assert!(!node.clear().is_empty());
    assert_eq!(node.of(11).keys(), old.keys());
    assert_eq!(node.of(11).sites.len(), 2);
}

#[test]
fn another_key_under_the_same_address_is_not_taken_for_the_same() {
    // Not possible here with real keys, so the slot just holds another one.
    let site = prefix_of_seed(1);
    let mut now = with_sites(&[1]);
    now.slots.insert(site.clone(), seed(9));
    now.read_only = true;
    let node = Node::with([(11, with_sites(&[1])), (NOW, now)]);
    assert!(!node.clear().is_empty());
    assert_eq!(node.of(11).keys(), [seed(1)].into());
}

#[test]
fn a_list_with_a_site_that_the_current_one_lacks_stays() {
    let node = Node::with([(11, with_sites(&[1, 2])), (NOW, with_sites(&[1]))]);
    assert_eq!(node.clear().len(), 1);
    assert!(node.of(11).keys().is_empty());
    assert_eq!(node.of(11).sites.len(), 2);
    assert_eq!(node.of(NOW).keys(), [seed(1), seed(2)].into());
}

#[test]
fn a_list_that_says_more_about_the_owner_stays() {
    let mut now = with_sites(&[1]);
    now.sites[0].is_owner = false;
    let node = Node::with([(11, with_sites(&[1])), (NOW, now)]);
    assert_eq!(node.clear().len(), 1);
    assert_eq!(node.of(11).sites.len(), 1);
}

/// V7 cannot hand out the key of a site, so nothing shows what is overwritten.
#[test]
fn a_slot_that_cannot_be_read_needs_the_key_of_the_same_site() {
    // The current delegate answers with the key in its single slot.
    let mut now = with_sites(&[2]);
    now.slots.clear();
    now.single = Some(seed(9));
    let node = Node::with([(6, with_sites(&[2])), (NOW, now)]);
    assert_eq!(node.clear().len(), 1);
    assert_eq!(node.of(6).keys(), [seed(2)].into());
    assert_eq!(node.of(6).sites.len(), 1);
}

#[test]
fn a_key_of_a_site_that_its_list_lacks_is_cleared_too() {
    for generation in [6, 11] {
        let mut old = with_sites(&[1, 2]);
        old.sites.clear();
        // The current list has site 1, and only the page knows site 2.
        let mut now = with_sites(&[1, 2]);
        now.sites.pop();
        let node = Node::with([(generation, old), (NOW, now)]);
        let page = [prefix_of_seed(2)];
        block_on(clear_old_copies(
            &node,
            &key_of(NOW),
            &[entry(generation)],
            None,
            &page,
        ));
        assert!(node.of(generation).keys().is_empty(), "{generation}");
    }
}

/// V12 took over the keys of V5 and V10, but not their sites.
#[test]
fn a_key_whose_site_only_an_older_list_or_slot_names_is_cleared_too() {
    let fresh = || {
        let single = Delegate {
            single: Some(seed(3)),
            ..Default::default()
        };
        let mut last = with_sites(&[1, 2, 3]);
        last.sites.truncate(1);
        let now = with_sites(&[1]);
        Node::with([(4, single), (9, with_sites(&[2])), (11, last), (NOW, now)])
    };
    let earlier = [4, 9, 11].map(entry);
    // As the walk does it, which is through with the newest first.
    let clear = |node: &Node| {
        for only in [Some(11), Some(9), Some(4), None] {
            block_on(clear_old_copies(node, &key_of(NOW), &earlier, only, &[]));
        }
    };
    let whole = fresh();
    clear(&whole);
    for answers in 0..=whole.asked.get() {
        let node = fresh();
        node.answers.set(Some(answers));
        clear(&node);
        node.answers.set(None);
        clear(&node);
        for generation in [4, 9, 11] {
            let keys = node.of(generation).keys();
            assert!(keys.is_empty(), "V{} after {answers}", generation + 1);
        }
        assert_eq!(node.of(NOW).keys(), (1..=3).map(seed).collect());
    }
}

#[test]
fn a_list_that_an_open_tab_changes_is_not_replaced() {
    let node = Node::with([(11, with_sites(&[1, 2])), (NOW, with_sites(&[1, 2]))]);
    let channel = Before(&node, |node: &Node, _: &_, _: &_| {
        if node.asked.get() == 1 {
            let mut delegates = node.delegates.borrow_mut();
            let removed = KnownSiteRecord::tombstone(prefix_of_seed(2));
            delegates.get_mut(&11).unwrap().sites[1] = removed;
        }
    });
    block_on(clear_old_copies(
        &channel,
        &key_of(NOW),
        &[entry(11)],
        None,
        &[],
    ));
    assert!(node.of(11).sites[1].is_tombstone());
}

/// Passes requests on, after `before` has seen them.
struct Before<'a, F>(&'a Node, F);

impl<F: Fn(&Node, &DelegateKey, &DelegateRequest)> DeltaDelegateChannel for Before<'_, F> {
    type Error = &'static str;
    async fn request(
        &self,
        target: &DelegateKey,
        request: DelegateRequest,
    ) -> Result<Option<DelegateResponse>, Self::Error> {
        (self.1)(self.0, target, &request);
        self.0.request(target, request).await
    }
}

#[test]
fn a_site_that_an_open_tab_adds_to_an_earlier_delegate_is_not_forgotten() {
    let fresh = || Node::with([(11, with_sites(&[1, 2])), (NOW, with_sites(&[1, 2]))]);
    let whole = fresh();
    whole.clear();
    let steps = whole.asked.get();
    for step in 0..steps {
        let node = fresh();
        let replaces = Cell::new(false);
        let channel = Before(&node, |node: &Node, _: &_, request: &_| {
            if node.asked.get() == step {
                replaces.set(matches!(request, DelegateRequest::StoreKnownSites { .. }));
                let mut delegates = node.delegates.borrow_mut();
                let old = delegates.get_mut(&11).unwrap();
                old.slots.insert(prefix_of_seed(3), seed(3));
                old.sites.push(site(&prefix_of_seed(3), "s"));
            }
        });
        block_on(clear_old_copies(
            &channel,
            &key_of(NOW),
            &[entry(11)],
            None,
            &[],
        ));
        // One round trip is left open, as in `save_known_sites`.
        let listed = node
            .of(11)
            .sites
            .iter()
            .any(|r| r.prefix == prefix_of_seed(3));
        assert_eq!(listed, !replaces.get(), "{step} of {steps}");
        assert!(node.of(11).keys().contains(&seed(3)) || node.of(NOW).keys().contains(&seed(3)));
    }
}

/// V12 has another key in the slot of site 1, whose key is in V5 too.
#[test]
fn another_key_in_a_slot_is_kept_and_does_not_keep_the_rest() {
    let single = Delegate {
        single: Some(seed(1)),
        ..Default::default()
    };
    let mut last = with_sites(&[1, 2]);
    last.slots.insert(prefix_of_seed(1), seed(9));
    for now in [with_sites(&[1, 2]), with_sites(&[])] {
        let mut now = now;
        now.sites = last.sites.clone();
        let has_it = !now.slots.is_empty();
        let node = Node::with([(4, single.clone()), (11, last.clone()), (NOW, now)]);
        node.clear();
        // Only once the key of site 1 is safe, which the other may have hidden.
        assert_eq!(node.of(11).keys().contains(&seed(9)), !has_it);
        node.clear();
        node.clear();
        let held = node.of(NOW).keys();
        if has_it {
            assert_eq!(held, [seed(1), seed(2), seed(9)].into());
            assert!(node.of(4).keys().is_empty() && node.of(11).keys().is_empty());
            assert!(node.of(11).sites.is_empty());
        } else {
            // The walk brings it. Until then nothing is given up.
            assert_eq!(node.of(4).keys(), [seed(1)].into());
            assert_eq!(held, [seed(2)].into());
        }
    }
}

/// Sends as the page does, among the requests that the page sends itself.
struct Page;

impl DeltaDelegateChannel for Page {
    type Error = &'static str;
    async fn request(
        &self,
        target: &DelegateKey,
        request: DelegateRequest,
    ) -> Result<Option<DelegateResponse>, Self::Error> {
        let slot = wasm_transport::send(target, &request);
        Ok(correlation::ReplyFuture { slot }.await)
    }
}

/// Run `task` in a page, with `node` answering everything in order.
fn in_page<T>(node: &Node, task: impl std::future::Future<Output = T>) -> T {
    // Nothing is left of an earlier page.
    delegate::SENT_REQUESTS.with(|sent| sent.borrow_mut().clear());
    wasm_transport::abort_pending();
    let mut dom = VirtualDom::new(|| rsx! {});
    dom.rebuild_in_place();
    dom.in_runtime(|| {
        let mut task = std::pin::pin!(task);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let mut sent = std::collections::VecDeque::new();
        loop {
            if let std::task::Poll::Ready(done) = task.as_mut().poll(&mut cx) {
                return done;
            }
            sent.extend(delegate::SENT_REQUESTS.with(std::cell::RefCell::take));
            let (to, request) = sent.pop_front().expect("waits for a reply in vain");
            let generation = delegate::legacy_generation_of(&to).map_or(NOW, |g| g as u32);
            let mut delegates = node.delegates.borrow_mut();
            let there = delegates.get_mut(&generation);
            let Some(reply) = there.and_then(|d| d.answer(generation, request)) else {
                continue;
            };
            drop(delegates);
            let mut payload = vec![];
            ciborium::ser::into_writer(&reply, &mut payload).unwrap();
            let reply = ApplicationMessage::new(payload);
            let reply = vec![OutboundDelegateMsg::ApplicationMessage(reply)];
            delegate::handle_delegate_response(to, reply);
        }
    })
}

/// For such a site the page asks every delegate for the key whenever a list
/// arrives, and "no key" does not say which site it is about.
#[test]
fn an_own_site_without_a_key_does_not_keep_the_other_keys_from_being_cleared() {
    let lineage = delta_delegate_lineage(delegate::LEGACY_DELEGATES);
    for (generations, with_key, without) in [
        (vec![11], 1, 1),
        (vec![11], 4, 1),
        (vec![11], 3, 3),
        (vec![10, 11], 2, 1),
        (vec![6], 2, 1),
        (vec![4, 6, 9, 11], 3, 2),
    ] {
        let keys: Vec<u8> = (1..=with_key).collect();
        let mut old = with_sites(&keys);
        let missing = (20..20 + without).map(|t| site(&prefix_of_seed(t), "s"));
        old.sites.extend(missing);
        let now = Delegate {
            sites: old.sites.clone(),
            ..Default::default()
        };
        let mut all: Vec<_> = generations.iter().map(|g| (*g, old.clone())).collect();
        if generations == [6] {
            // V7 cannot hand out its keys.
            all.push((NOW, with_sites(&keys)));
        } else {
            all.push((NOW, now));
        }
        let node = Node::with(all);
        let there = |e: &&DelegateLineageEntry| generations.contains(&e.generation);
        let earlier: Vec<_> = lineage.iter().filter(there).cloned().collect();
        let current = delegate::current_delegate_key();
        in_page(
            &node,
            clear_old_copies(&Page, &current, &earlier, None, &[]),
        );
        for generation in generations.iter().filter(|g| **g >= FIRST_WITH_SITE_SLOTS) {
            let left = node.of(*generation).keys();
            assert!(left.is_empty(), "{generations:?}: V{}", generation + 1);
        }
        assert_eq!(node.of(NOW).keys(), keys.into_iter().map(seed).collect());
    }
}

/// A site that moved has the same key at both addresses.
#[test]
fn a_reply_about_the_old_address_does_not_stand_for_the_new_one() {
    let (old_site, new_site) = (prefix_of_seed(5), second_site());
    let mut old = with_sites(&[5]);
    old.slots.insert(new_site.clone(), seed(5));
    let node = Node::with([(11, old), (NOW, with_sites(&[5]))]);
    struct AboutTheOld<'a>(&'a Node, String);
    impl DeltaDelegateChannel for AboutTheOld<'_> {
        type Error = &'static str;
        async fn request(
            &self,
            target: &DelegateKey,
            mut request: DelegateRequest,
        ) -> Result<Option<DelegateResponse>, Self::Error> {
            if let DelegateRequest::GetSigningKeyForPrefix { prefix } = &mut request {
                if *target == key_of(NOW) {
                    prefix.clone_from(&self.1);
                }
            }
            self.0.request(target, request).await
        }
    }
    let channel = AboutTheOld(&node, old_site);
    let sites = [new_site.clone()];
    block_on(clear_old_copies(
        &channel,
        &key_of(NOW),
        &[entry(11)],
        None,
        &sites,
    ));
    assert!(node.of(11).keys().is_empty());
    assert_eq!(node.of(NOW).slots.get(&new_site), Some(&seed(5)));
}

/// A reply to another request of the page that is taken for ours.
#[test]
fn a_mixed_up_reply_never_clears_a_key_that_was_not_seen() {
    struct MixedUp<'a>(&'a Node, usize, u8);
    impl DeltaDelegateChannel for MixedUp<'_> {
        type Error = &'static str;
        async fn request(
            &self,
            target: &DelegateKey,
            request: DelegateRequest,
        ) -> Result<Option<DelegateResponse>, Self::Error> {
            let answer = self.0.request(target, request).await?;
            let mix_up = self.0.asked.get() == self.1;
            Ok(match answer {
                // The same delegate does hold this key too.
                Some(DelegateResponse::SigningKey(_)) if mix_up => {
                    let held = self.0.of(u32::from(target.bytes()[0])).keys();
                    let other = held.contains(&seed(self.2)).then(|| seed(self.2));
                    Some(match other {
                        Some(key) => DelegateResponse::SigningKey(key.to_vec()),
                        None => DelegateResponse::Error(ERR_NO_SIGNING_KEY.into()),
                    })
                }
                Some(DelegateResponse::Error(_)) if mix_up => {
                    Some(DelegateResponse::SigningKey(BLANK_KEY.to_vec()))
                }
                answer => answer,
            })
        }
    }
    let mut old = with_sites(&[1, 2, 3]);
    old.single = Some(seed(4));
    for now in [with_sites(&[]), with_sites(&[1]), with_sites(&[1, 2, 3])] {
        for step in 1..60 {
            for other in 1..=4 {
                let node = Node::with([(11, old.clone()), (NOW, now.clone())]);
                let channel = MixedUp(&node, step, other);
                block_on(clear_old_copies(
                    &channel,
                    &key_of(NOW),
                    &[entry(11)],
                    None,
                    &[],
                ));
                let mut held = node.of(11).keys();
                held.extend(node.of(NOW).keys());
                assert_eq!(held, (1..=4).map(seed).collect(), "{step} {other}");
            }
        }
    }
}

#[test]
fn the_walk_takes_nothing_from_a_cleared_delegate() {
    let site = prefix_of_seed(1);
    let mut cleared = diff::DelegateFixture::modern();
    cleared.legacy_key = Some(BLANK_KEY);
    cleared.per_prefix_keys.insert(site.clone(), BLANK_KEY);
    let mut now = diff::DelegateFixture::modern();
    now.known_sites = vec![diff::site(&site, "s")];
    now.per_prefix_keys.insert(site.clone(), seed(1));
    let (landed, predecessors) = diff::run_adoption(&diff::Fixture {
        predecessors: vec![cleared],
        successor: now,
    });
    assert_eq!(landed.signing_keys, [(site, seed(1))].into());
    assert_eq!(predecessors, [diff::Classification::NoData]);
}

/// The newest comes first, and does not wait for those the node does not have.
#[test]
fn a_delegate_is_cleared_as_soon_as_the_walk_is_through_with_it() {
    let mut old = diff::DelegateFixture::modern();
    old.per_prefix_keys.insert(prefix_of_seed(1), seed(1));
    old.known_sites = vec![diff::site(&prefix_of_seed(1), "s")];
    let mut missing = old.clone();
    missing.reachable = false;
    let fixture = diff::Fixture {
        predecessors: vec![old.clone(), missing, old],
        successor: diff::DelegateFixture::modern(),
    };
    let node = diff::FakeNode::new(&fixture);
    let told = RefCell::new(Vec::new());
    let mut markers = TellDone {
        markers: diff::MemoryMarkers::default(),
        done: |key: &DelegateKey| {
            let asked = node
                .log
                .borrow()
                .iter()
                .any(|(k, _)| *k == diff::gen_hash(1));
            told.borrow_mut().push((key.bytes()[31], asked));
        },
    };
    let now = diff::delegate_key(diff::successor_key_bytes());
    let lineage = fixture.lineage();
    let walk = run_delegate_migration(&node, &mut markers, now, &lineage, vec![]);
    block_on(walk);
    assert!(markers
        .load(&diff::delegate_key(diff::gen_hash(0)))
        .unwrap()
        .is_some());
    // The last of the three was told before the missing one was asked.
    assert_eq!(*told.borrow(), [(2, false), (0, true)]);
}

#[test]
fn later_generations_keep_what_they_hold() {
    let node = Node::with([(12, with_sites(&[1])), (13, with_sites(&[1]))]);
    block_on(clear_old_copies(
        &node,
        &key_of(13),
        &[entry(12)],
        None,
        &[],
    ));
    assert_eq!(node.asked.get(), 0);
    // The last one that is cleared is the one before the delegate knew Delta's
    // addresses.
    let v12 = super::super::delegate::LEGACY_DELEGATES[CLEARED_GENERATIONS as usize - 1].1;
    let hash = "386466880f5ea96a279146f9c0f658ae18a4bd74c8b0736e715b3d6296ab9a07";
    assert_eq!(hex::encode(v12), hash);
}
