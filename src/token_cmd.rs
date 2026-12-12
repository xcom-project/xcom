//! `xcom pair --token` and `xcom pair --via-ssh HOST`: pairing from the home,
//! so that nobody reads a code on the worker. Both make a join token and wait
//! for one machine to use it (`pair::offer`). `--token` prints the line that
//! `xcom join` takes, for a person to run on the other machine. `--via-ssh`
//! runs it there over ssh.

use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::net::{IpAddr, UdpSocket};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;

use crate::mdns;
use crate::pair::offer::{Offer, Settings};
use crate::pair::store::role_of_peer;
use crate::pair::token::{self, Secret, DEFAULT_LIFE};
use crate::pair::{Local, Paired};
use crate::pair_cmd::{Output, PairArgs};
use crate::private_dir::PrivateDir;
use crate::ssh::{self, Endpoint, Master, WorkerUser};
use crate::tls::Identity;
use crate::trust::{self, How, Role};

/// How long `--via-ssh` waits for the home's side to report, once ssh says
/// the join succeeded. The home stores the worker before it replies, so this
/// is slack for a thread to be scheduled.
const RESULT_SLACK: Duration = Duration::from_secs(10);

pub(crate) fn run(args: &PairArgs, output: &Output) -> Result<()> {
    let life = match &args.life {
        Some(text) => token::parse_life(text)?,
        None => DEFAULT_LIFE,
    };
    let joiner = args.joiner_role();
    let (key, _) = crate::device_cmd::own_key()?;
    let local = Local {
        identity: Identity::new(&key)?,
        role: role_of_peer(joiner),
        name: mdns::local_name(),
        store: trust::store_path()?,
        chosen_name: args.name.clone(),
    };
    match &args.via_ssh {
        Some(host) => via_ssh(args, (local, life), host, output),
        None => mint(args, (local, life), output),
    }
}

/// `--token`: opens the listener, prints the join line, and waits.
fn mint(args: &PairArgs, (local, life): (Local, Duration), output: &Output) -> Result<()> {
    let home = local.identity.id();
    let joiner = role_of_peer(local.role);
    let secret = Secret::fresh()?;
    let settings = Settings::new(args.listen.clone(), life);
    let offer = Offer::open(local, settings, secret.clone(), How::Token)?;
    let listen = offer.local_addr()?;
    let address = format!("{}:{}", advertised_host(args, listen.ip())?, listen.port());
    let line = token::join_line(&address, &home, &secret);
    announce(
        output,
        &line,
        (&address, &home.to_string(), &secret),
        (joiner, life),
    );
    let paired = offer.run(&|note| tell(output, note))?;
    output.paired(&paired);
    Ok(())
}

fn announce(
    output: &Output,
    line: &str,
    (address, home, secret): (&str, &str, &Secret),
    (joiner, life): (Role, Duration),
) {
    match output.is_json() {
        true => println!(
            "{}",
            json!({
                "event": "token",
                "join": line,
                "address": address,
                "device_id": home,
                "secret": secret.reveal(),
                "role": joiner.label(),
                "expires_in_secs": life.as_secs(),
            })
        ),
        false => {
            eprintln!(
                "xcom pair: this token lives {} s and admits one machine, joining as a {joiner}. \
                 Run this line on it:\n",
                life.as_secs()
            );
            println!("{line}");
            eprintln!(
                "\nThe line holds the secret: send it only over a channel you trust. The secret \
                 goes in on stdin, so `ps` does not show it; your shell history keeps the line."
            );
        }
    }
}

fn tell(output: &Output, note: &str) {
    output.event(
        &format!("xcom pair: {note}"),
        json!({"event": "note", "message": note}),
    );
}

/// The host a joining machine dials: `--advertise`, else the listen address
/// if it names one machine, else this machine's address on the route to the
/// rest of the network.
fn advertised_host(args: &PairArgs, listen: IpAddr) -> Result<String> {
    if let Some(host) = &args.advertise {
        ssh::check_host(host)?;
        return Ok(host.clone());
    }
    if !listen.is_unspecified() {
        return Ok(listen.to_string());
    }
    route_address()
        .map(|ip| ip.to_string())
        .context("cannot tell which of this machine's addresses the other machine can reach; give it with --advertise HOST")
}

/// The address this machine would send from toward the wider network. A UDP
/// socket that is only connected sends nothing.
fn route_address() -> Result<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect("192.0.2.1:9")?;
    Ok(socket.local_addr()?.ip())
}

/// `--via-ssh HOST`: opens the listener, runs `xcom join` on HOST over ssh
/// with the secret on its stdin, and waits for the home's side to finish.
fn via_ssh(
    args: &PairArgs,
    (local, life): (Local, Duration),
    host: &str,
    output: &Output,
) -> Result<()> {
    ssh::check_host(host)?;
    let home = local.identity.id();
    let secret = Secret::fresh()?;
    let settings = Settings::new(args.listen.clone(), life);
    let offer = Offer::open(local, settings, secret.clone(), How::Ssh)?;
    let port = offer.local_addr()?.port();
    let scratch = PrivateDir::create("via-ssh")?;
    let master = open_master(host, &scratch)?;
    let from = match &args.advertise {
        Some(host) => host.clone(),
        None => address_seen_from(&master)?,
    };
    let xcom = match args.install {
        true => crate::push::push_binary(&master, WorkerUser::Login)
            .with_context(|| format!("cannot push xcom to {host}"))?,
        false => "xcom".to_string(),
    };
    tell(
        output,
        &format!("joining {host} over ssh, from {from}:{port}"),
    );
    let cancel = offer.canceller();
    let (done, result) = mpsc::channel();
    let out = *output;
    std::thread::spawn(move || {
        let _ = done.send(offer.run(&|note| tell(&out, note)));
    });
    let words = [
        xcom,
        "join".into(),
        format!("{from}:{port}"),
        home.to_string(),
        "-".into(),
    ];
    let words = with_joiner_role(words.to_vec(), args.joiner_role());
    if let Err(e) = run_join(&master, &words, &secret, host) {
        cancel.store(true, std::sync::atomic::Ordering::SeqCst);
        return Err(explain(e, args.install));
    }
    let paired: Paired = result.recv_timeout(RESULT_SLACK).map_err(|_| {
        anyhow!("ssh ran `xcom join` but this machine never heard the join finish")
    })??;
    output.paired(&paired);
    Ok(())
}

/// `xcom join` is a worker unless told otherwise, so only another role needs
/// the flag.
fn with_joiner_role(mut words: Vec<String>, joiner: Role) -> Vec<String> {
    if joiner != Role::Worker {
        words.extend(["--as".into(), joiner.label().into()]);
    }
    words
}

fn open_master(host: &str, scratch: &PrivateDir) -> Result<Master> {
    let endpoint = Endpoint {
        host: host.to_string(),
        known_hosts: ssh::known_hosts_path()?,
        control_path: ssh::control_path_from_env(),
        login: None,
        port: None,
    };
    Master::open(&endpoint, scratch.path())
}

/// This machine's address as the worker's sshd saw it connect: the address
/// the worker can dial back, through any NAT in between.
fn address_seen_from(master: &Master) -> Result<String> {
    let script = r#"printf %s "${SSH_CONNECTION%% *}""#;
    let argv: Vec<&OsStr> = ["sh", "-c", script].map(OsStr::new).into();
    let seen = master
        .run(&argv)
        .context("cannot ask the worker where ssh came from")?;
    match seen.trim().parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => Ok(ip.to_string()),
        _ => bail!(
            "the worker did not report an IPv4 address for this machine (it said '{}'); give \
             one with --advertise HOST",
            seen.trim()
        ),
    }
}

/// Runs `xcom join` on the worker and feeds it the secret on stdin.
fn run_join(master: &Master, words: &[String], secret: &Secret, host: &str) -> Result<()> {
    let argv: Vec<OsString> = words.iter().map(OsString::from).collect();
    let refs: Vec<&OsStr> = argv.iter().map(OsString::as_os_str).collect();
    let mut child = master
        .command(&refs)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run ssh")?;
    let mut stdin = child.stdin.take().context("ssh has no stdin")?;
    // A worker that fails at once closes the pipe; its stderr says why.
    let _ = writeln!(stdin, "{}", secret.reveal());
    drop(stdin);
    let out = child.wait_with_output()?;
    match out.status.success() {
        true => Ok(()),
        false => bail!(
            "`xcom join` failed on {host} ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

fn explain(e: anyhow::Error, installed: bool) -> anyhow::Error {
    let text = format!("{e:#}");
    let missing = text.contains("not found") || text.contains("exit status: 127");
    match (missing, installed) {
        (true, false) => {
            anyhow!("{text}. Install xcom there, or run again with --install to push this one")
        }
        (_, true) if text.contains("Exec format") || text.contains("cannot execute") => anyhow!(
            "{text}. --install pushes this machine's own xcom, which runs only on a machine of \
             the same operating system and architecture; install xcom there yourself"
        ),
        _ => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_joiner_that_is_not_a_worker_is_given_the_role_flag() {
        let words = vec!["xcom".to_string(), "join".to_string()];
        assert_eq!(with_joiner_role(words.clone(), Role::Worker), words);
        let home = with_joiner_role(words, Role::Home);
        assert_eq!(&home[2..], ["--as", "home"]);
    }
}
