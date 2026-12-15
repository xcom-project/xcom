//! The xcom command line where there is no worker (macOS and other Unix):
//! the device identity, the trust store, pairing by code, mDNS discovery, an
//! `xcom serve` that only announces, `xcom doctor` of this machine and the
//! MCP server. Runs and workers need Linux.

use clap::{Parser, Subcommand};

use xcom::device_cmd;
use xcom::trust::Role;

#[derive(Parser)]
#[command(
    name = "xcom",
    version,
    about = "xcom on a platform with no worker: pair, trust, discover and check"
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
    /// Check this machine: its device key, its paired workers and the xcom
    /// on PATH, each failure with its fix. Workers are checked from Linux.
    Doctor {
        /// Print one JSON object for programs instead of lines for people.
        #[arg(long)]
        json: bool,
    },
    /// Serve the Model Context Protocol on standard input and output. Here
    /// it lists paired machines and runs doctor; the run tools need Linux
    /// (docs/mcp.md).
    Mcp,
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
    /// Run one command as root once you approve it in a dialog that shows
    /// the exact command. It is for a coding agent, which has no terminal
    /// to type a password in. xcom runs `sudo -A -k -- COMMAND`, and sudo
    /// asks xcom's dialog for the password, which goes to sudo alone. sudo
    /// caches no login, so one approval runs one command. The command reads
    /// xcom's standard input.
    #[command(after_long_help = "\
If a sudoers rule with NOPASSWD covers the command, sudo runs it with no dialog, \
as a typed sudo would. On macOS the dialog is osascript. With no dialog, or a command \
longer than 1000 characters, nothing runs: xcom prints the sudo line to run in your \
own terminal and exits 75. A cancelled dialog or a refused password runs nothing and \
exits 77. Every such case ends with a line that starts `xcom sudo: nothing ran`; read \
that line, since the command's own status can be any number. If sudoers does not \
allow the command, sudo says so itself and exits 1.")]
    Sudo {
        #[arg(
            required = true,
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "COMMAND"
        )]
        command: Vec<String>,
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
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if let Some(code) = xcom::sudo::as_askpass(&args) {
        std::process::exit(code)
    }
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            std::process::exit(if e.use_stderr() { 125 } else { 0 })
        }
    };
    let (what, result) = match cli.command {
        Commands::Sudo { command } => std::process::exit(xcom::sudo::run(&command)),
        Commands::Doctor { json } => std::process::exit(xcom::doctor_local::run_local(json)),
        Commands::Mcp => std::process::exit(xcom::mcp::run()),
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
