#![allow(unexpected_cfgs)]

use ciborium::{de::from_reader, ser::into_writer};
use delta_site_v2::{SiteDelta, SiteId, SiteState, SiteSummary};
use freenet_stdlib::prelude::*;
use serde::{de::DeserializeOwned, Serialize};

#[allow(dead_code)]
struct Contract;

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, ContractError> {
    from_reader(bytes).map_err(|e| ContractError::Deser(e.to_string()))
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>, ContractError> {
    let mut buf = Vec::new();
    into_writer(value, &mut buf).map_err(|e| ContractError::Other(e.to_string()))?;
    Ok(buf)
}

fn invalid(reason: String) -> ContractError {
    ContractError::InvalidUpdateWithInfo { reason }
}

fn site_id(parameters: &Parameters<'_>) -> Result<SiteId, ContractError> {
    SiteId::from_params(parameters.as_ref()).map_err(ContractError::Deser)
}

fn apply(
    site: &SiteId,
    state: Option<SiteState>,
    delta: SiteDelta,
) -> Result<Option<SiteState>, ContractError> {
    match state {
        Some(mut state) => state.apply(site, delta).map(|()| state),
        None => SiteState::from_delta(site, delta),
    }
    .map(Some)
    .map_err(invalid)
}

#[contract]
impl ContractInterface for Contract {
    fn validate_state(
        parameters: Parameters<'static>,
        state: State<'static>,
        _related: RelatedContracts<'static>,
    ) -> Result<ValidateResult, ContractError> {
        let site = site_id(&parameters)?;
        let site_state: SiteState = decode(state.as_ref())?;
        // Nodes compare states byte by byte, so one site must have one encoding.
        if encode(&site_state)? != state.as_ref() {
            return Err(invalid("the state is not in its canonical encoding".into()));
        }
        site_state.verify(&site).map_err(invalid)?;
        Ok(ValidateResult::Valid)
    }

    fn update_state(
        parameters: Parameters<'static>,
        state: State<'static>,
        data: Vec<UpdateData<'static>>,
    ) -> Result<UpdateModification<'static>, ContractError> {
        let site = site_id(&parameters)?;
        let mut current: Option<SiteState> = match state.as_ref() {
            [] => None,
            bytes => Some(decode(bytes)?),
        };
        for update in data {
            let (new_state, delta) = match &update {
                UpdateData::State(s) => (s.as_ref(), &[][..]),
                UpdateData::Delta(d) => (&[][..], d.as_ref()),
                UpdateData::StateAndDelta { state, delta } => (state.as_ref(), delta.as_ref()),
                _ => return Err(invalid("unexpected kind of update".into())),
            };
            if !new_state.is_empty() {
                current = apply(&site, current, decode::<SiteState>(new_state)?.into())?;
            }
            // An empty delta means that the sender had nothing to add.
            if !delta.is_empty() {
                current = apply(&site, current, decode(delta)?)?;
            }
        }
        let bytes = match &current {
            Some(s) => encode(s)?,
            None => Vec::new(),
        };
        Ok(UpdateModification::valid(State::from(bytes)))
    }

    fn summarize_state(
        parameters: Parameters<'static>,
        state: State<'static>,
    ) -> Result<StateSummary<'static>, ContractError> {
        let site = site_id(&parameters)?;
        let summary = match state.as_ref() {
            [] => SiteSummary::default(),
            bytes => decode::<SiteState>(bytes)?.summarize(&site),
        };
        Ok(StateSummary::from(encode(&summary)?))
    }

    fn get_state_delta(
        parameters: Parameters<'static>,
        state: State<'static>,
        summary: StateSummary<'static>,
    ) -> Result<StateDelta<'static>, ContractError> {
        let site = site_id(&parameters)?;
        if state.as_ref().is_empty() {
            return Ok(StateDelta::from(Vec::new()));
        }
        let peer: SiteSummary = match summary.as_ref() {
            [] => SiteSummary::default(),
            bytes => decode(bytes)?,
        };
        let delta = decode::<SiteState>(state.as_ref())?.delta_for(&site, &peer);
        // Nodes read zero bytes, and only that, as "nothing to send".
        let bytes = if delta.is_empty() {
            Vec::new()
        } else {
            encode(&delta)?
        };
        Ok(StateDelta::from(bytes))
    }
}

#[cfg(test)]
mod tests;
