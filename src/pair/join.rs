//! The machine that joins: `xcom join ADDRESS HOME-ID SECRET`. It dials the
//! home, which it knows by device ID, proves it holds the secret, and stores
//! the home. The home's half is `offer`.
//!
//! ```text
//! worker (xcom join)                           home (xcom pair --token)
//!   TLS 1.3, raw keys, ALPN xcom-join/1; the worker admits only HOME-ID
//!   Join{version, role, name, proof}      ->
//!                                         <-   Joined{name}  or  Refused{reason}
//! ```
//!
//! `proof` is `HMAC(secret, worker key || home key || TLS exporter)`: see
//! `token`.

use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use super::proto::{hex, PairError};
use super::session::{dial_channel, Channel, Pinned, JOINING};
use super::store::{self, Met};
use super::token::Secret;
use super::{Local, Paired, EXCHANGE_TIMEOUT};
use crate::tls::{read_message, write_message, Observer, Refusal, TlsEndpoint};
use crate::trust::{check_name, How, Made};

/// The version of this exchange, also in the ALPN name `xcom-join/1`.
pub const JOIN_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "msg", rename_all = "snake_case")]
pub enum Msg {
    Join {
        version: u32,
        /// The role the joining machine plays.
        role: String,
        name: String,
        /// Hex of the proof that the sender holds the secret.
        proof: String,
    },
    Joined {
        /// How the home names itself.
        name: String,
    },
    Refused {
        reason: String,
    },
}

/// Dials the home at `endpoint`, which must carry the home's device ID as
/// its pin, and joins it with `secret`. The pin is what the join line says
/// the home is: a machine that shows another key is refused before any proof
/// is sent, so the secret is never offered to it.
pub fn join_with(local: &Local, endpoint: &TlsEndpoint, secret: &Secret) -> Result<Paired> {
    let home = endpoint
        .pin
        .context("a join names the home it joins by its device ID")?;
    let heard: Arc<Mutex<Option<Refusal>>> = Arc::default();
    let hear = Arc::clone(&heard);
    let observer: Observer = Arc::new(move |why| {
        *hear.lock().unwrap_or_else(|p| p.into_inner()) = Some(why.clone());
    });
    let hint = "Check the address, and that `xcom pair --token` is still running on the home";
    let dialed = dial_channel(
        JOINING,
        &local.identity,
        endpoint,
        Arc::new(Pinned(home)),
        observer,
        hint,
        EXCHANGE_TIMEOUT,
    );
    let mut channel = dialed.map_err(|e| {
        let refusal = heard.lock().unwrap_or_else(|p| p.into_inner()).take();
        match refusal {
            Some(Refusal::NotPinned { got, .. }) => anyhow!(
                "the machine at {}:{} is device {got}, not the home {home} that the join line \
                 names; nothing was sent to it. Check the address; if it is right, someone on \
                 the network is answering for the home, so do not join over this network",
                endpoint.host,
                endpoint.port
            ),
            _ => anyhow::Error::new(e),
        }
    })?;
    join_over(local, &mut channel, secret)
}

/// Proves the secret over a channel that is already open, and stores the home
/// if it accepts. `join_with` is this behind the pinned dial; it is public
/// so that a test can put a relay on the channel.
pub fn join_over(local: &Local, channel: &mut Channel, secret: &Secret) -> Result<Paired> {
    channel.allow(EXCHANGE_TIMEOUT);
    let proof = secret.prove(&channel.binding);
    let join = Msg::Join {
        version: JOIN_VERSION,
        role: local.role.label().to_string(),
        name: local.name.clone(),
        proof: hex(&proof),
    };
    write_message(&mut *channel, &join)?;
    let reply: Msg = read_message(&mut *channel).context("the home did not answer the join")?;
    match reply {
        Msg::Joined { name } => {
            check_name(&name).map_err(|_| PairError::BadName(name.clone()))?;
            let met = Met {
                id: channel.peer,
                offered_name: name,
                chosen_name: local.chosen_name.clone(),
                my_role: local.role,
                made: Made::now(How::Token),
            };
            let (peer, added) = store::record(&local.store, &met).context(
                "the home accepted this machine, but this machine's trust store could not take \
                 the home. Add it by hand: xcom trust add HOME-ID --name NAME --role home",
            )?;
            Ok(Paired {
                peer,
                added,
                my_role: local.role,
            })
        }
        Msg::Refused { reason } => bail!("the home refused the join: {reason}"),
        Msg::Join { .. } => Err(PairError::Violation("the home sent a join".into()).into()),
    }
}
