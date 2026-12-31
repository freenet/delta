use delta_core as v1;
use delta_site_v2::*;
use ed25519_dalek::SigningKey;
use freenet_crypto::{AlgId, SignatureSet, SigningKeySet, VerifyingKeySet};
use proptest::prelude::*;
use std::sync::LazyLock;

static SIGNER: LazyLock<SiteSigner> = LazyLock::new(|| SiteSigner::from_seed(&[7; 32]).unwrap());
static OTHER: LazyLock<SiteSigner> = LazyLock::new(|| SiteSigner::from_seed(&[8; 32]).unwrap());

fn config(version: u64, name: &str) -> SiteConfig {
    SiteConfig {
        version,
        name: name.into(),
        description: "about".into(),
        moved_from: Some([3; 32]),
    }
}

fn live(title: &str, content: &str) -> PageBody {
    PageBody::Live {
        title: title.into(),
        content: content.into(),
        order: 10,
    }
}

fn hash<T: serde::Serialize>(value: &T) -> String {
    let mut bytes = vec![];
    ciborium::ser::into_writer(value, &mut bytes).unwrap();
    blake3::hash(&bytes).to_hex()[..16].to_string()
}

fn site() -> SiteState {
    let mut s = SIGNER.new_site(config(1, "name")).unwrap();
    s.pages
        .insert(1, SIGNER.sign_page(1, 100, live("Home", "hello")).unwrap());
    s.pages
        .insert(2, SIGNER.sign_page(2, 100, PageBody::Deleted).unwrap());
    s
}

// Addresses ------------------------------------------------------------------

/// If one of these changes, every site gets a new address.
#[test]
fn addresses_are_fixed() {
    assert_eq!(
        SIGNER.site().to_string(),
        "Fui9iuzVsP7egidPwKXE3uncyB26TgjKV"
    );
    let moved = SiteSigner::from_seed(&seed_from_v1(&[7; 32])).unwrap();
    assert_eq!(
        moved.site().to_string(),
        "Q9csdKWGX6ro4nMLqUXpmhnoDbZ4z6qtj"
    );
}

/// If one of these changes, existing signatures or stored sites stop working.
#[test]
fn signed_bytes_and_encodings_are_fixed() {
    assert_eq!(hash(&site()), "b21e44d69e98849f");
    assert_eq!(hash(&site().summarize(&SIGNER.site())), "887bf1017367aa31");
    let delta = site().delta_for(&SIGNER.site(), &SiteSummary::default());
    assert_eq!(hash(&delta), "b21e44d69e98849f");
    let never_moved = SiteConfig {
        moved_from: None,
        ..config(1, "name")
    };
    assert_eq!(
        hash(&SIGNER.new_site(never_moved).unwrap()),
        "5b0a7876ef8497f7"
    );
    let pointer = pointer_page(&OLD_SECRET, &old_site(), 1000).unwrap();
    assert_eq!(hash(&pointer), "b60b0538f5110b73");
    assert_eq!((MAX_PAGE_ID, MAX_CARRIED_PAGE_ID), (1000, 500));
}

#[test]
fn an_address_reads_back_and_nothing_else_does() {
    let id = SIGNER.site();
    let text = id.to_string();
    assert_eq!(text.parse(), Ok(id));
    assert_eq!(SiteId::from_params(id.as_bytes()), Ok(id));
    let v1_prefix = v1::pubkey_to_prefix(&SigningKey::from_bytes(&[7; 32]).verifying_key());
    for bad in [&v1_prefix, &text[..30], &format!("{text}1"), "", "0"] {
        assert!(bad.parse::<SiteId>().is_err(), "{bad} was accepted");
    }
    assert!(SiteId::from_params(&[0; 23]).is_err());
    assert!(SiteId::from_params(&[0; 32]).is_err());
}

#[test]
fn the_address_commits_to_every_key_and_to_the_choice_of_keys() {
    let ours = SIGNER.owner();
    for i in 0..KEY_SET_ALGS.len() {
        let mut keys = ours.keys().to_vec();
        keys[i] = OTHER.owner().keys()[i].clone();
        let mixed = VerifyingKeySet::new(keys.clone()).unwrap();
        assert_ne!(SiteId::of(&mixed).unwrap(), SIGNER.site());
        let mut s = site();
        s.owner = mixed;
        assert!(s.verify(&SIGNER.site()).is_err());

        keys.remove(i);
        assert!(SiteId::of(&VerifyingKeySet::new(keys).unwrap()).is_err());
    }
    let four = [KEY_SET_ALGS, &[AlgId::ML_DSA_87]].concat();
    let four = SigningKeySet::from_seed(&[7; 32], &four).unwrap();
    assert!(SiteId::of(&four.verifying_keys()).is_err());
}

// Signatures -----------------------------------------------------------------

#[test]
fn every_field_is_signed() {
    let id = SIGNER.site();
    site().verify(&id).unwrap();
    type Change = fn(&mut SiteState);
    fn body(s: &mut SiteState) -> (&mut String, &mut String, &mut u32) {
        match &mut s.pages.get_mut(&1).unwrap().body {
            PageBody::Live {
                title,
                content,
                order,
            } => (title, content, order),
            PageBody::Deleted => unreachable!(),
        }
    }
    let changes: &[(&str, Change)] = &[
        ("version", |s| s.config.config.version += 1),
        ("name", |s| s.config.config.name.push('x')),
        ("description", |s| s.config.config.description.push('x')),
        ("name/description boundary", |s| {
            s.config.config.name = "namea".into();
            s.config.config.description = "bout".into();
        }),
        ("moved_from", |s| s.config.config.moved_from = Some([4; 32])),
        ("no moved_from", |s| s.config.config.moved_from = None),
        ("title", |s| body(s).0.push('x')),
        ("content", |s| body(s).1.push('x')),
        ("title/content boundary", |s| {
            *body(s).0 = "Homeh".into();
            *body(s).1 = "ello".into();
        }),
        ("order", |s| *body(s).2 += 1),
        ("stamp", |s| s.pages.get_mut(&1).unwrap().stamp += 1),
        ("live to deleted", |s| {
            s.pages.get_mut(&1).unwrap().body = PageBody::Deleted
        }),
        ("deletion stamp", |s| {
            s.pages.get_mut(&2).unwrap().stamp += 1
        }),
        ("page number", |s| {
            let p = s.pages.remove(&1).unwrap();
            s.pages.insert(3, p);
        }),
        ("deleted page number", |s| {
            let p = s.pages.remove(&2).unwrap();
            s.pages.insert(1, p);
        }),
    ];
    for (what, change) in changes {
        let mut s = site();
        change(&mut s);
        assert_ne!(s, site(), "{what} changed nothing");
        assert!(s.verify(&id).is_err(), "{what} is not signed");
    }
}

#[test]
fn both_signatures_are_needed_and_no_others_allowed() {
    let good = site().config.sigs;
    let wrong = OTHER.sign_config(config(1, "name")).unwrap().sigs;
    let extra = SigningKeySet::from_seed(&[7; 32], &[AlgId::ML_DSA_87])
        .unwrap()
        .sign(b"x", b"y")
        .unwrap();
    let set = |sigs: Vec<&freenet_crypto::Signature>| {
        SignatureSet::new(sigs.into_iter().cloned().collect()).unwrap()
    };
    let (ed, ml) = (&good.signatures()[0], &good.signatures()[1]);
    let (bad_ed, bad_ml) = (&wrong.signatures()[0], &wrong.signatures()[1]);
    for sigs in [
        set(vec![]),
        set(vec![ed]),
        set(vec![ml]),
        set(vec![ed, bad_ml]),
        set(vec![bad_ed, ml]),
        set(vec![ed, ml, &extra.signatures()[0]]),
    ] {
        let mut s = site();
        s.config.sigs = sigs.clone();
        assert!(s.verify(&SIGNER.site()).is_err());
        let mut s = site();
        s.pages.get_mut(&1).unwrap().sigs = sigs;
        assert!(s.verify(&SIGNER.site()).is_err());
    }
}

#[test]
fn page_numbers_are_limited() {
    assert!(SIGNER.sign_page(MAX_PAGE_ID, 1, live("", "")).is_ok());
    for id in [0, MAX_PAGE_ID + 1, u64::MAX] {
        assert!(SIGNER.sign_page(id, 1, live("", "")).is_err());
        let mut s = site();
        s.pages.insert(id, s.pages[&1].clone());
        let err = s.verify(&SIGNER.site()).unwrap_err();
        assert!(err.contains("is not in 1..=1000"), "{err}");
    }
}

// Merging --------------------------------------------------------------------

/// Records that collide on purpose: equal versions and times with different
/// contents, and pages that are both edited and deleted.
static POOL: LazyLock<Vec<SiteDelta>> = LazyLock::new(|| {
    let mut pool = vec![];
    for (version, name) in [(1, "a"), (2, "b"), (2, "c"), (3, "d")] {
        pool.push(SiteDelta {
            config: Some(SIGNER.sign_config(config(version, name)).unwrap()),
            ..Default::default()
        });
    }
    for id in 1..=2 {
        for (stamp, body) in [
            (5, live("t", "a")),
            (5, live("t", "b")),
            (6, live("u", "a")),
            (1, PageBody::Deleted),
            (9, PageBody::Deleted),
        ] {
            let page = SIGNER.sign_page(id, stamp, body).unwrap();
            pool.push(SiteDelta {
                pages: [(id, page)].into(),
                ..Default::default()
            });
        }
    }
    pool
});

fn build(picks: &[usize]) -> SiteState {
    let mut s = SIGNER.new_site(config(1, "start")).unwrap();
    for &i in picks {
        s.apply(&SIGNER.site(), POOL[i].clone()).unwrap();
    }
    s
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn order_and_repetition_do_not_matter(
        (picks, shuffled) in prop::collection::vec(0..14usize, 0..10)
            .prop_flat_map(|v| (Just(v.clone()), Just(v).prop_shuffle())),
    ) {
        let s = build(&picks);
        s.verify(&SIGNER.site()).unwrap();
        prop_assert_eq!(&s, &build(&shuffled));
        prop_assert_eq!(&s, &build(&[picks.clone(), picks].concat()));
    }

    #[test]
    fn two_peers_agree_after_one_exchange(
        x in prop::collection::vec(0..14usize, 0..8),
        y in prop::collection::vec(0..14usize, 0..8),
    ) {
        let id = SIGNER.site();
        let (a, b) = (build(&x), build(&y));
        let (to_b, to_a) = (
            a.delta_for(&id, &b.summarize(&id)),
            b.delta_for(&id, &a.summarize(&id)),
        );
        let (mut a2, mut b2) = (a.clone(), b.clone());
        a2.apply(&id, to_a.clone()).unwrap();
        b2.apply(&id, to_b).unwrap();
        prop_assert_eq!(&a2, &b2);
        // Merging the whole state gives the same as merging the difference.
        let mut whole = a.clone();
        whole.apply(&id, b.into()).unwrap();
        prop_assert_eq!(&whole, &a2);
        // Nothing to send exactly when the peer would learn nothing.
        prop_assert_eq!(to_a.is_empty(), a2 == a);
        prop_assert!(a2.delta_for(&id, &b2.summarize(&id)).is_empty());
    }
}

#[test]
fn a_deletion_beats_any_edit() {
    for picks in [[6, 7], [7, 6]] {
        assert_eq!(build(&picks).pages[&1].body, PageBody::Deleted);
    }
}

#[test]
fn the_newest_config_and_page_win() {
    for (first, second) in [(1, 3), (3, 1)] {
        assert_eq!(build(&[first, second]).config.config.version, 3);
    }
    for picks in [[4, 5, 6], [6, 5, 4]] {
        assert_eq!(build(&picks).pages[&1].stamp, 6);
    }
}

#[test]
fn the_rank_covers_the_signatures() {
    let mut other = site();
    other.config.sigs = OTHER.sign_config(config(1, "name")).unwrap().sigs;
    let ranks = [site(), other].map(|s| s.summarize(&SIGNER.site()).config);
    assert_ne!(ranks[0], ranks[1]);
}

#[test]
fn page_numbers_run_out_instead_of_overflowing() {
    let mut s = SIGNER
        .new_site(SiteConfig {
            moved_from: None,
            ..config(1, "n")
        })
        .unwrap();
    assert_eq!(s.next_page_id(), Some(1));
    let page = SIGNER.sign_page(1, 1, PageBody::Deleted).unwrap();
    s.pages.insert(1, page.clone());
    assert_eq!(s.next_page_id(), Some(2));
    s.pages.insert(MAX_PAGE_ID, page);
    assert_eq!(s.next_page_id(), None);
    assert_eq!(s.next_config("m".into(), "".into()).version, 2);
}

#[test]
fn a_peer_with_nothing_gets_everything() {
    let id = SIGNER.site();
    let all = site().delta_for(&id, &SiteSummary::default());
    assert_eq!(SiteState::from_delta(&id, all.clone()), Ok(site()));
    for missing in [
        SiteDelta {
            owner: None,
            ..all.clone()
        },
        SiteDelta {
            config: None,
            ..all
        },
    ] {
        assert!(SiteState::from_delta(&id, missing).is_err());
    }
}

#[test]
fn a_bad_update_changes_nothing() {
    let id = SIGNER.site();
    let good_config = SIGNER.sign_config(config(9, "new")).unwrap();
    let forged = OTHER.sign_page(1, 999, live("forged", "")).unwrap();
    let mut s = site();
    let both = SiteDelta {
        config: Some(good_config),
        pages: [(1, forged)].into(),
        ..Default::default()
    };
    assert!(s.apply(&id, both).is_err());
    assert_eq!(s, site());
    let foreign = OTHER.new_site(config(9, "other")).unwrap();
    assert!(s.apply(&id, foreign.into()).is_err());
    assert_eq!(s, site());
}

// Moving ---------------------------------------------------------------------

const OLD_SECRET: [u8; 32] = [9; 32];

fn old_site() -> v1::SiteState {
    let key = SigningKey::from_bytes(&OLD_SECRET);
    let config = v1::SiteConfig {
        version: 4,
        name: "Old".into(),
        description: "d".into(),
    };
    let mut s = v1::SiteState::new(config, &key);
    for id in 1..=2 {
        let page = v1::Page::new_with_order(id, format!("P{id}"), "[[2]]".into(), 50, 20, &key);
        s.upsert_page(id, page, &s.owner.clone()).unwrap();
    }
    let gone = v1::SignedPageDeletion::new(2, 60, &key);
    s.delete_page(&gone, &s.owner.clone()).unwrap();
    s
}

/// Merge a page into the old site as the first contract does.
fn publish_v1(old: &mut v1::SiteState, id: u64, page: v1::Page) {
    let mut update = old.clone();
    update.pages.insert(id, page);
    let params = v1::SiteParameters::from_owner(&old.owner);
    old.merge(&params, &update).unwrap();
    old.verify(&params).unwrap();
}

#[test]
fn a_moved_site_keeps_its_content_and_both_sides_agree() {
    let mut old = old_site();
    let ContinuedSite {
        signer,
        state: new,
        left_out,
    } = continue_site(&OLD_SECRET, &old).unwrap();
    assert!(left_out.is_empty());
    new.verify(&signer.site()).unwrap();
    assert_eq!(new.config.config.version, 4);
    assert_eq!(new.config.config.name, "Old");
    assert_eq!(new.config.config.description, "d");
    let page = &new.pages[&1];
    assert_eq!(page.stamp, 50);
    let expected = PageBody::Live {
        title: "P1".into(),
        content: "[[2]]".into(),
        order: 20,
    };
    assert_eq!(page.body, expected);
    assert_eq!(new.pages[&2].body, PageBody::Deleted);
    assert_eq!(new.pages[&2].stamp, 60);

    assert_eq!(moved_to(&old), None);
    assert!(!move_confirmed(&old, &new));
    let pointer = pointer_page(&OLD_SECRET, &old, 1000).unwrap();
    publish_v1(&mut old, POINTER_PAGE_ID, pointer);
    assert_eq!(moved_to(&old), Some(signer.site()));
    assert!(move_confirmed(&old, &new));
    // The pointer does not become a page of the new site.
    assert_eq!(continue_site(&OLD_SECRET, &old).unwrap().state, new);
}

#[test]
fn a_move_needs_both_sides() {
    let mut old = old_site();
    let moved = continue_site(&OLD_SECRET, &old).unwrap();
    let pointer = pointer_page(&OLD_SECRET, &old, 1000).unwrap();
    publish_v1(&mut old, POINTER_PAGE_ID, pointer);
    assert!(move_confirmed(&old, &moved.state));
    let config = moved.state.config.config;
    // The right address, but it does not name the old key.
    for moved_from in [None, Some([1; 32])] {
        let config = SiteConfig {
            moved_from,
            ..config.clone()
        };
        let new = moved.signer.new_site(config).unwrap();
        assert!(!move_confirmed(&old, &new));
    }
    // It names the old key, but the old site points elsewhere.
    assert!(!move_confirmed(&old, &OTHER.new_site(config).unwrap()));
}

/// Both sites go on after the move, and the old one is carried over again.
#[test]
fn late_changes_to_the_old_site_never_touch_what_is_new() {
    let key = SigningKey::from_bytes(&OLD_SECRET);
    let mut old = old_site();
    let ContinuedSite {
        signer,
        state: mut new,
        ..
    } = continue_site(&OLD_SECRET, &old).unwrap();
    let id = signer.site();

    let number = new.next_page_id().unwrap();
    assert_eq!(number, MAX_CARRIED_PAGE_ID + 1);
    let added = signer.sign_page(number, 70, live("new", "")).unwrap();
    new.pages.insert(number, added.clone());
    let renamed = new.next_config("New".into(), "".into());
    assert_eq!(renamed.moved_from, Some(old.owner.to_bytes()));
    new.config = signer.sign_config(renamed).unwrap();
    let config = new.config.clone();
    // The next page and rename go on from there.
    assert_eq!(new.next_page_id(), Some(number + 1));
    let again = new.next_config("Newer".into(), "".into());
    assert_eq!(again.version, config.config.version + 1);

    // At the old address: an edit, new pages, a deletion and many renames.
    let page = |id: u64, t: &str| v1::Page::new(id, t.into(), "".into(), 80, &key);
    publish_v1(&mut old, 1, page(1, "late"));
    publish_v1(&mut old, 3, page(3, "late too"));
    publish_v1(&mut old, number, page(number, "same number"));
    let gone = v1::SignedPageDeletion::new(number + 1, 90, &key);
    old.delete_page(&gone, &old.owner.clone()).unwrap();
    let late = v1::SiteConfig {
        version: u32::MAX,
        name: "late".into(),
        description: "".into(),
    };
    old.config = v1::SignedConfig::new(late, &key);

    let again = continue_site(&OLD_SECRET, &old).unwrap();
    assert_eq!(again.left_out, [number]);
    new.apply(&id, again.state.into()).unwrap();
    new.verify(&id).unwrap();
    assert_eq!(new.pages[&1].stamp, 80);
    assert_eq!(new.pages[&3].body, live0("late too"));
    assert_eq!(new.pages[&number], added);
    assert_eq!(new.pages.len(), 4);
    assert_eq!(new.config, config);
}

fn live0(title: &str) -> PageBody {
    PageBody::Live {
        title: title.into(),
        content: String::new(),
        order: 0,
    }
}

#[test]
fn a_page_with_a_high_number_does_not_stop_the_move() {
    let key = SigningKey::from_bytes(&OLD_SECRET);
    let mut old = old_site();
    for id in [MAX_CARRIED_PAGE_ID, 5000, u64::MAX - 1] {
        publish_v1(
            &mut old,
            id,
            v1::Page::new(id, "t".into(), "".into(), 1, &key),
        );
    }
    let gone = v1::SignedPageDeletion::new(5000, 2, &key);
    old.delete_page(&gone, &old.owner.clone()).unwrap();
    let moved = continue_site(&OLD_SECRET, &old).unwrap();
    moved.state.verify(&moved.signer.site()).unwrap();
    assert_eq!(moved.left_out, [u64::MAX - 1]);
    let kept: Vec<_> = moved.state.pages.keys().copied().collect();
    assert_eq!(kept, [1, 2, MAX_CARRIED_PAGE_ID]);
}

#[test]
fn only_our_own_exact_text_is_a_pointer() {
    let key = SigningKey::from_bytes(&OLD_SECRET);
    let old = old_site();
    let real = pointer_page(&OLD_SECRET, &old, 1000).unwrap();
    for (title, content) in [
        ("This site has moved", format!("{}x", real.content)),
        ("This site has moved", format!("x{}", real.content)),
        ("this site has moved", real.content.clone()),
        ("This site has moved", real.content.replace('`', "")),
    ] {
        let mut s = old.clone();
        publish_v1(&mut s, 0, v1::Page::new(0, title.into(), content, 1, &key));
        assert_eq!(moved_to(&s), None);
        // A real pointer replaces it, even if the clock is behind.
        let pointer = pointer_page(&OLD_SECRET, &s, 0).unwrap();
        publish_v1(&mut s, 0, pointer);
        assert!(moved_to(&s).is_some());
    }
    // Title and content are compared as one text.
    let text = format!("{}{}", real.title, real.content);
    for split in [0, 3, real.title.len() + 9, text.len()] {
        let (title, content) = text.split_at(split);
        let page = v1::Page::new(0, title.into(), content.into(), 1, &key);
        let mut s = old.clone();
        publish_v1(&mut s, 0, page);
        assert!(moved_to(&s).is_some());
    }
}

#[test]
fn a_move_that_cannot_work_is_refused() {
    let old = old_site();
    assert!(continue_site(&[1; 32], &old).is_err());
    assert!(pointer_page(&[1; 32], &old, 1).is_err());

    let key = SigningKey::from_bytes(&OLD_SECRET);
    let mut deleted = old.clone();
    let gone = v1::SignedPageDeletion::new(0, 1, &key);
    deleted.delete_page(&gone, &old.owner).unwrap();
    assert!(pointer_page(&OLD_SECRET, &deleted, 1).is_err());

    let mut broken = old;
    broken.config.config.name.push('x');
    assert!(continue_site(&OLD_SECRET, &broken).is_err());
}
