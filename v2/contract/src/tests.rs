use super::*;
use delta_site_v2::{PageBody, SiteConfig, SiteSigner};
use std::sync::LazyLock;

static SIGNER: LazyLock<SiteSigner> = LazyLock::new(|| SiteSigner::from_seed(&[7; 32]).unwrap());

fn params() -> Parameters<'static> {
    Parameters::from(SIGNER.site().as_bytes().to_vec())
}

fn site(pages: u64) -> SiteState {
    let config = SiteConfig {
        version: 1,
        name: "n".into(),
        description: String::new(),
        moved_from: None,
    };
    let mut s = SIGNER.new_site(config).unwrap();
    for id in 1..=pages {
        let body = PageBody::Live {
            title: "t".into(),
            content: "c".into(),
            order: 0,
        };
        s.pages.insert(id, SIGNER.sign_page(id, 5, body).unwrap());
    }
    s
}

fn bytes(s: &SiteState) -> Vec<u8> {
    encode(s).unwrap()
}

fn valid(params: Parameters<'static>, state: Vec<u8>) -> bool {
    let result = Contract::validate_state(params, State::from(state), Default::default());
    matches!(result, Ok(ValidateResult::Valid))
}

fn update(state: Vec<u8>, data: Vec<UpdateData<'static>>) -> Result<Vec<u8>, ContractError> {
    Contract::update_state(params(), State::from(state), data)
        .map(|m| m.new_state.unwrap().as_ref().to_vec())
}

fn delta(from: &SiteState, to: &[u8]) -> Vec<u8> {
    let summary = Contract::summarize_state(params(), State::from(to.to_vec())).unwrap();
    Contract::get_state_delta(params(), State::from(bytes(from)), summary)
        .unwrap()
        .as_ref()
        .to_vec()
}

#[test]
fn a_site_is_valid_only_at_its_own_address() {
    assert!(valid(params(), bytes(&site(2))));
    let other = SiteSigner::from_seed(&[8; 32]).unwrap().site();
    assert!(!valid(
        Parameters::from(other.as_bytes().to_vec()),
        bytes(&site(2))
    ));
    assert!(!valid(Parameters::from(vec![]), bytes(&site(2))));
    assert!(!valid(params(), vec![]));
}

#[test]
fn only_the_canonical_encoding_is_valid() {
    let mut trailing = bytes(&site(1));
    trailing.push(0);
    assert!(!valid(params(), trailing));

    // The same map in another order.
    let mut value: ciborium::Value = from_reader(&bytes(&site(1))[..]).unwrap();
    value.as_map_mut().unwrap().reverse();
    let reversed = encode(&value).unwrap();
    assert_eq!(decode::<SiteState>(&reversed).unwrap(), site(1));
    assert!(!valid(params(), reversed));

    let mut value: ciborium::Value = from_reader(&bytes(&site(1))[..]).unwrap();
    let extra = ("note".into(), "unsigned".into());
    value.as_map_mut().unwrap().push(extra);
    assert!(!valid(params(), encode(&value).unwrap()));
}

#[test]
fn updates_arrive_as_states_or_deltas() {
    let (small, big) = (site(1), site(3));
    let d = delta(&big, &bytes(&small));
    let state = |s: &SiteState| UpdateData::State(State::from(bytes(s)));
    let delta = |d: &Vec<u8>| UpdateData::Delta(StateDelta::from(d.clone()));
    for (start, data) in [
        (vec![], vec![state(&big)]),
        (vec![], vec![state(&small), delta(&d)]),
        (bytes(&small), vec![delta(&d)]),
        (bytes(&small), vec![delta(&vec![]), state(&big)]),
        (bytes(&big), vec![state(&small)]),
        (
            vec![],
            vec![UpdateData::StateAndDelta {
                state: State::from(bytes(&small)),
                delta: StateDelta::from(d.clone()),
            }],
        ),
    ] {
        let result = update(start, data).unwrap();
        assert!(valid(params(), result.clone()));
        assert_eq!(result, bytes(&big));
    }
    assert!(update(vec![], vec![delta(&d)]).is_err());
}

#[test]
fn a_forged_update_is_refused() {
    let mut forged = site(1);
    forged.pages.get_mut(&1).unwrap().stamp += 1;
    let data = vec![UpdateData::State(State::from(bytes(&forged)))];
    assert!(update(bytes(&site(1)), data.clone()).is_err());
    assert!(update(vec![], data).is_err());
}

#[test]
fn nothing_to_send_is_zero_bytes() {
    let (small, big) = (site(1), site(3));
    assert!(delta(&big, &bytes(&big)).is_empty());
    assert!(delta(&small, &bytes(&big)).is_empty());
    assert!(!delta(&big, &bytes(&small)).is_empty());
    let everything = delta(&big, &[]);
    let data = vec![UpdateData::Delta(StateDelta::from(everything))];
    assert_eq!(update(vec![], data).unwrap(), bytes(&big));
}
