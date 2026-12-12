//! `xcom join`: the command that runs on the machine that is to be paired,
//! from the line `xcom pair --token` printed on the home. Results go to
//! stdout, as a line for a person or one JSON object for a program
//! (`--json`); errors go to stderr.

use std::io::BufRead;

use anyhow::{Context, Result};
use serde_json::json;

use crate::device::DeviceId;
use crate::mdns;
use crate::pair::join::join_with;
use crate::pair::token::Secret;
use crate::pair::Local;
use crate::pair_cmd::Output;
use crate::tls::{Identity, TlsEndpoint};
use crate::trust::{self, Role};

/// Join the home that printed this line: dial it, prove the secret, and
/// trust it. The home is known by its device ID, so a machine that answers
/// with another key is refused before the secret is sent.
#[derive(clap::Args)]
pub struct JoinArgs {
    /// Where the home listens, as printed by `xcom pair --token`.
    #[arg(value_name = "HOST[:PORT]")]
    pub address: String,
    /// The home's device ID.
    #[arg(value_name = "HOME-ID")]
    pub home: String,
    /// The secret, 32 hex digits. `-` reads it from one line of stdin, so
    /// that it does not show in a process list.
    #[arg(value_name = "SECRET")]
    pub secret: String,
    /// The role this machine plays: `worker` (the home may place work here)
    /// or `home`. The token says which it was made for. Default: worker.
    #[arg(long = "as", value_enum, value_name = "ROLE", conflicts_with = "role")]
    pub as_role: Option<Role>,
    /// Deprecated: use --as.
    #[arg(long, value_enum, hide = true)]
    pub role: Option<Role>,
    /// What to call the home here, in place of the name it gives.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Print one JSON object per line for programs.
    #[arg(long)]
    pub json: bool,
}

pub fn run(args: JoinArgs) -> Result<()> {
    if let Some(old) = args.role {
        eprintln!("xcom join: --role is deprecated and will be removed; use --as {old}");
    }
    let output = Output::new(args.json);
    let result = join(&args, &output);
    if let (Err(e), true) = (&result, args.json) {
        println!("{}", json!({"event": "failed", "error": format!("{e:#}")}));
    }
    result
}

fn join(args: &JoinArgs, output: &Output) -> Result<()> {
    let home: DeviceId = args.home.parse().context(
        "the second word after `xcom join` is the home's device ID, as the line prints it",
    )?;
    let mut endpoint = TlsEndpoint::parse(&args.address)
        .context("the first word after `xcom join` is the home's HOST:PORT")?;
    endpoint.pin = Some(home);
    let secret = Secret::parse(&secret_text(&args.secret)?)?;
    let (key, _) = crate::device_cmd::own_key()?;
    let local = Local {
        identity: Identity::new(&key)?,
        role: args.as_role.or(args.role).unwrap_or(Role::Worker),
        name: mdns::local_name(),
        store: trust::store_path()?,
        chosen_name: args.name.clone(),
    };
    let paired = join_with(&local, &endpoint, &secret)?;
    output.paired(&paired);
    Ok(())
}

/// The secret as given, or the first line of stdin for `-`.
fn secret_text(given: &str) -> Result<String> {
    if given != "-" {
        return Ok(given.to_string());
    }
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("cannot read the secret from stdin")?;
    Ok(line)
}
