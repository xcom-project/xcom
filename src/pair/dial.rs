//! The machine that connects: `xcom pair HOST[:PORT]`. It tries once.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::session::open_client;
use super::store::{self, Met};
use super::{Local, Paired, Request, Ui, EXCHANGE_TIMEOUT};
use crate::tls::TlsEndpoint;
use crate::trust::{How, Made, TrustStore};

/// Connects to a machine in pairing mode, swaps commitments and nonces, asks
/// the person to compare the code, and pairs if both people confirm. `window`
/// is how long the whole thing may take, a person's time included. There is
/// no retry: a second attempt is a second guess for whoever sits in the
/// middle, and the person decides whether to make it.
pub fn pair_with(
    local: &Local,
    endpoint: &TlsEndpoint,
    window: Duration,
    ui: &dyn Ui,
) -> Result<Paired> {
    let end = Instant::now() + window;
    let mut channel = open_client(&local.identity, endpoint, EXCHANGE_TIMEOUT)?;
    channel.allow(EXCHANGE_TIMEOUT);
    let seen = channel.exchange(local.role, &local.name)?;
    let met = Met {
        id: channel.peer,
        offered_name: seen.name.clone(),
        chosen_name: local.chosen_name.clone(),
        my_role: seen.my_role,
        made: Made::now(How::Code),
    };
    let held = TrustStore::load(&local.store)?;
    let will_pair = store::plan(&held, &met)?;
    let request = Request {
        from: format!("{}:{}", endpoint.host, endpoint.port),
        own: local.identity.id(),
        own_name: local.name.clone(),
        peer: channel.peer,
        seen: seen.clone(),
        will_pair,
    };
    let confirmed = ui.ask(&request, end.saturating_duration_since(Instant::now()));
    channel.allow(end.saturating_duration_since(Instant::now()));
    channel.decide(confirmed)?;
    let (peer, added) = store::record(&local.store, &met)
        .context("both people confirmed, but the trust store could not be written")?;
    Ok(Paired {
        peer,
        added,
        my_role: seen.my_role,
    })
}
