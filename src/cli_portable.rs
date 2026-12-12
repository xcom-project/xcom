//! The xcom command line where there is no worker (macOS and other Unix):
//! the device identity, the trust store, pairing by code, mDNS discovery, and
//! an `xcom serve` that only announces. Runs and workers need Linux.

use clap::{Parser, Subcommand};

use xcom::device_cmd;
use xcom::trust::Role;

#[derive(Parser)]
#[command(
    name = "xcom",
    version,
    about = "xcom on a platform with no worker: pair, trust and discover"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Print this machine's device ID, making its key on first use.
    Id {
        /// Print one JSON object for programs instead of the ID alone.
        #[arg(long)]
        json: bool,
    },
    Pair(xcom::pair_cmd::PairArgs),
    /// Join the home that printed a line with `xcom pair --token`.
    Join(xcom::join_cmd::JoinArgs),
    /// List the paired devices that mDNS finds on this network now.
    Discover {
        #[arg(long)]
        json: bool,
    },
    /// Pair devices: list, add or remove the machines this one trusts.
    Trust {
        #[command(subcommand)]
        action: TrustAction,
    },
    /// Announce this machine by mDNS and close every connection. This
    /// platform cannot run work, so nothing is served.
    Serve {
        #[arg(long, default_value = "127.0.0.1:7620", value_name = "ADDR:PORT")]
        listen: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        no_mdns: bool,
    },
}

#[derive(Subcommand)]
enum TrustAction {
    Add {
        id: String,
        #[arg(long, value_name = "NAME")]
        name: String,
        #[arg(long, value_enum, required = true, value_delimiter = ',')]
        role: Vec<Role>,
    },
    List {
        #[arg(long)]
        json: bool,
    },
    Remove {
        #[arg(value_name = "NAME_OR_ID")]
        target: String,
    },
    Set {
        #[arg(value_name = "NAME_OR_ID")]
        target: String,
        #[arg(
            long = "address",
            value_name = "HOST[:PORT]",
            required_unless_present = "no_address"
        )]
        address: Vec<String>,
        #[arg(long, conflicts_with = "address")]
        no_address: bool,
    },
}

pub fn main() {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            std::process::exit(if e.use_stderr() { 125 } else { 0 })
        }
    };
    let (what, result) = match cli.command {
        Commands::Id { json } => ("id", device_cmd::id(json)),
        Commands::Pair(args) => ("pair", xcom::pair_cmd::run(args)),
        Commands::Join(args) => ("join", xcom::join_cmd::run(args)),
        Commands::Discover { json } => ("discover", xcom::discover_cmd::run(json)),
        Commands::Trust { action } => ("trust", trust(action)),
        Commands::Serve {
            listen,
            json,
            no_mdns,
        } => (
            "serve",
            device_cmd::announce_only(device_cmd::ServeArgs {
                listen,
                max_sessions: 0,
                json,
                advertise: !no_mdns,
            }),
        ),
    };
    if let Err(e) = result {
        eprintln!("xcom: {what}: {e:#}");
        std::process::exit(125)
    }
}

fn trust(action: TrustAction) -> anyhow::Result<()> {
    match action {
        TrustAction::Add { id, name, role } => device_cmd::trust_add(device_cmd::TrustAdd {
            id,
            name,
            roles: role,
        }),
        TrustAction::List { json } => device_cmd::trust_list(json),
        TrustAction::Remove { target } => device_cmd::trust_remove(&target),
        TrustAction::Set {
            target, address, ..
        } => device_cmd::trust_set(&target, &address),
    }
}
