#![cfg(target_os = "linux")]
//! mDNS on one box. The tests use their own UDP port, never 5353, and the
//! loopback interface with multicast loop on.

use std::time::Duration;

mod support;

use xcom::device::DeviceKey;
use xcom::mdns::{browse, Advert, Advertiser, Mode, Network};
use xcom::trust::Role;

fn net(port: u16) -> Network {
    Network {
        port,
        loopback: true,
    }
}

fn serve_advert(name: &str, port: u16) -> Advert {
    Advert {
        mode: Mode::Serve,
        id: DeviceKey::generate().unwrap().id(),
        name: name.into(),
        port,
        role: None,
        address: Some("127.0.0.1".parse().unwrap()),
    }
}

#[test]
fn an_advertisement_is_found_by_a_browser_with_its_id_name_and_port() {
    let net = net(35301);
    let advert = serve_advert("worker", 7620);
    let _up = Advertiser::start(&net, &advert).unwrap();
    let found = browse(
        &net,
        Duration::from_secs(5),
        Duration::from_millis(200),
        |f| !f.is_empty(),
    )
    .unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].id, advert.id);
    assert_eq!(found[0].name, "worker");
    assert_eq!(found[0].port, 7620);
    assert_eq!(found[0].mode, Mode::Serve);
    assert_eq!(found[0].role, None);
    assert_eq!(
        found[0].addresses,
        vec!["127.0.0.1".parse::<std::net::Ipv4Addr>().unwrap()]
    );
    let _ = Role::Home;
}

#[test]
fn a_record_that_names_a_low_port_is_ignored() {
    let net = net(35306);
    let _up = Advertiser::start(&net, &serve_advert("evil", 80)).unwrap();
    let found = browse(
        &net,
        Duration::from_secs(1),
        Duration::from_millis(200),
        |f| !f.is_empty(),
    )
    .unwrap();
    assert!(found.is_empty(), "{found:?}");
}

#[test]
fn a_record_whose_arch_or_name_holds_control_characters_is_dropped() {
    let net = net(35307);
    let id = DeviceKey::generate().unwrap().id().to_string();
    let good = |name: &'static str, arch: &'static str| -> Vec<(&'static str, String)> {
        vec![
            ("v", "5".into()),
            ("id", id.clone()),
            ("name", name.into()),
            ("mode", "serve".into()),
            ("arch", arch.into()),
        ]
    };
    for (n, (name, arch)) in [
        ("worker", "x86_64\u{1b}[2J"),
        ("worker", "x86_64\n"),
        ("ze\u{1b}ro", "x86_64"),
        ("worker\nxcom: injected", "x86_64"),
        ("worker", ""),
        (
            "worker",
            "a-very-long-architecture-name-that-nobody-has-ever-built-for",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let props = good(name, arch);
        let refs: Vec<(&str, &str)> = props.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let _record = support::forge(35307, &format!("bad-{n}-serve"), 7700 + n as u16, &refs);
        let found = browse(
            &net,
            Duration::from_millis(800),
            Duration::from_millis(200),
            |f| !f.is_empty(),
        )
        .unwrap();
        assert!(
            found.is_empty(),
            "kept a record with name {name:?} arch {arch:?}: {found:?}"
        );
    }
    // The same forger with clean values is believed, so the test is not
    // passing because nothing is ever found.
    let props = good("worker", "x86_64");
    let refs: Vec<(&str, &str)> = props.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let _record = support::forge(35307, "clean-serve", 7790, &refs);
    let found = browse(
        &net,
        Duration::from_secs(5),
        Duration::from_millis(200),
        |f| !f.is_empty(),
    )
    .unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].arch, "x86_64");
}

#[test]
fn a_search_keeps_listening_for_a_short_time_after_it_has_what_it_needed() {
    let net = net(35308);
    let browsing = {
        let net = net.clone();
        std::thread::spawn(move || {
            // "Enough" is any record at all, as soon as one answers.
            browse(
                &net,
                Duration::from_secs(5),
                Duration::from_millis(700),
                |f| !f.is_empty(),
            )
            .unwrap()
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    let first = serve_advert("first", 7701);
    let _a = Advertiser::start(&net, &first).unwrap();
    std::thread::sleep(Duration::from_millis(250));
    let second = serve_advert("second", 7702);
    let _b = Advertiser::start(&net, &second).unwrap();
    let found = browsing.join().unwrap();
    assert_eq!(
        found.len(),
        2,
        "the second record came 250 ms after the first: {found:?}"
    );
}

mod auto {
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use xcom::device::{DeviceId, DeviceKey};
    use xcom::discover::auto::{find, Lookup, Search};
    use xcom::discover::seen::{Seen, Spot};
    use xcom::mdns::{Advert, Advertiser, Found, Mode, Network};
    use xcom::trust::{Peer, Role, TrustStore};

    use super::{net, serve_advert};

    fn paired(devices: &[(&DeviceId, &str, &[Role])]) -> TrustStore {
        let mut store = TrustStore::default();
        for (id, name, roles) in devices {
            store
                .add(Peer {
                    id: **id,
                    name: (*name).into(),
                    roles: roles.iter().copied().collect(),
                    made: None,
                })
                .unwrap();
        }
        store
    }

    fn found(id: DeviceId, name: &str, mode: Mode, ip: &str) -> Found {
        Found {
            instance: format!("{name}-{ip}.{}._xcom._tcp.local.", id.short()),
            mode,
            id,
            name: name.into(),
            version: 5,
            arch: std::env::consts::ARCH.into(),
            role: None,
            port: 7620,
            addresses: vec![ip.parse::<Ipv4Addr>().unwrap()],
        }
    }

    fn id() -> DeviceId {
        DeviceKey::generate().unwrap().id()
    }

    fn match_found(store: &TrustStore, found: &[Found]) -> Search {
        match_with(store, found, &Seen::default())
    }

    fn match_with(store: &TrustStore, found: &[Found], seen: &Seen) -> Search {
        let lookup = Lookup {
            store,
            arch: std::env::consts::ARCH,
            seen,
            seed: 7,
        };
        xcom::discover::auto::match_found(&lookup, found)
    }

    #[test]
    fn a_paired_worker_that_answers_becomes_a_candidate_pinned_to_its_id() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let search = match_found(
            &store,
            &[found(wrk, "worker-host", Mode::Serve, "192.0.2.41")],
        );
        assert_eq!(search.candidates.len(), 1);
        let c = &search.candidates[0];
        assert_eq!(
            c.name, "worker",
            "the name is the one the owner gave when pairing"
        );
        assert_eq!(c.device_id.as_deref(), Some(wrk.to_string().as_str()));
        assert_eq!(c.tls_port, Some(7620));
        assert_eq!(c.addresses, vec!["192.0.2.41".to_string()]);
        assert!(search.missing.is_empty() && search.ignored.is_empty());
    }

    #[test]
    fn a_device_that_moved_to_a_new_address_is_still_found_by_its_id() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let before = match_found(&store, &[found(wrk, "worker", Mode::Serve, "192.0.2.41")]);
        let after = match_found(&store, &[found(wrk, "worker", Mode::Serve, "192.0.2.99")]);
        assert_eq!(
            before.candidates[0].addresses,
            vec!["192.0.2.41".to_string()]
        );
        assert_eq!(
            after.candidates[0].addresses,
            vec!["192.0.2.99".to_string()]
        );
        assert_eq!(
            before.candidates[0].device_id,
            after.candidates[0].device_id
        );
    }

    #[test]
    fn each_address_of_each_record_is_its_own_candidate_and_records_lend_each_other_nothing() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let real = found(wrk, "worker", Mode::Serve, "192.0.2.41");
        let mut forged = found(wrk, "aaa", Mode::Serve, "192.0.2.66");
        forged.port = 9999;
        forged.addresses.push("192.0.2.67".parse().unwrap());
        let search = match_found(&store, &[forged, real]);
        let tries: Vec<(String, u16)> = search
            .candidates
            .iter()
            .map(|c| (c.addresses.join(","), c.tls_port.unwrap()))
            .collect();
        let mut tries = tries;
        tries.sort();
        assert_eq!(
            tries,
            vec![
                ("192.0.2.41".to_string(), 7620),
                ("192.0.2.66".to_string(), 9999),
                ("192.0.2.67".to_string(), 9999),
            ],
            "every address keeps the port of its own record"
        );
        assert!(search
            .candidates
            .iter()
            .all(|c| c.addresses.len() == 1 && c.name == "worker"));
    }

    #[test]
    fn a_record_of_another_architecture_is_passed_over_and_does_not_fail_the_worker() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let real = found(wrk, "worker", Mode::Serve, "192.0.2.41");
        let mut forged = found(wrk, "aaa", Mode::Serve, "192.0.2.66");
        forged.arch = "riscv64".into();
        let search = match_found(&store, &[forged.clone(), real]);
        assert_eq!(search.candidates.len(), 1, "{search:?}");
        assert_eq!(
            search.candidates[0].addresses,
            vec!["192.0.2.41".to_string()]
        );
        assert!(search.other_arch.is_empty());
        // When every record names another architecture, the worker is
        // reported as such, not as missing.
        let only_forged = match_found(&store, &[forged]);
        assert!(only_forged.candidates.is_empty() && only_forged.missing.is_empty());
        assert_eq!(
            only_forged.other_arch,
            vec![("worker".to_string(), "riscv64".to_string())]
        );
    }

    #[test]
    fn forged_records_that_sort_below_the_real_one_do_not_displace_it_from_the_tries() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let mut records: Vec<Found> = (0..40u8)
            .map(|n| found(wrk, &format!("f{n}"), Mode::Serve, &format!("10.0.0.{n}")))
            .collect();
        records.push(found(wrk, "worker", Mode::Serve, "192.0.2.41"));
        let search = match_found(&store, &records);
        assert_eq!(
            search.candidates.len(),
            41,
            "no count cuts the real one off"
        );
        assert!(search
            .candidates
            .iter()
            .any(|c| c.addresses[0] == "192.0.2.41"));
    }

    #[test]
    fn the_tries_are_bounded_in_number_whatever_the_flood() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let flood: Vec<Found> = (0..600u32)
            .map(|n| {
                found(
                    wrk,
                    "f",
                    Mode::Serve,
                    &format!("10.{}.{}.{}", n / 250, (n / 25) % 10, n % 25),
                )
            })
            .collect();
        let search = match_found(&store, &flood);
        assert_eq!(
            search.candidates.len(),
            xcom::discover::auto::MAX_CANDIDATES_PER_WORKER
        );
    }

    #[test]
    fn the_cap_is_what_the_budget_can_try_and_one_address_gets_a_few_records() {
        // 16 at once, 3 s each, 8 s in all: three rounds of 16.
        assert_eq!(xcom::discover::auto::MAX_CANDIDATES_PER_WORKER, 48);
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let mut records: Vec<Found> = (0..200u16)
            .map(|n| {
                let mut f = found(wrk, &format!("c{n}"), Mode::Serve, "10.0.0.2");
                f.port = 20000 + n;
                f
            })
            .collect();
        records.push(found(wrk, "worker", Mode::Serve, "192.0.2.41"));
        let search = match_found(&store, &records);
        let from_one_address = search
            .candidates
            .iter()
            .filter(|c| c.addresses[0] == "10.0.0.2")
            .count();
        assert!(
            from_one_address <= 4,
            "{from_one_address} tries for one address"
        );
        assert!(search
            .candidates
            .iter()
            .any(|c| c.addresses[0] == "192.0.2.41"));
    }

    /// A forged record can list the real worker's address among its own. The
    /// remembered address is taken out before any grouping or cut, so no
    /// crowd of such records evicts it.
    #[test]
    fn forged_records_that_list_the_real_address_cannot_evict_the_remembered_one() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let real_addr = "192.0.2.41".to_string();
        let mut records: Vec<Found> = (0..60u16)
            .map(|n| {
                let mut f = found(wrk, &format!("f{n}"), Mode::Serve, "192.0.2.41");
                f.addresses
                    .push(format!("198.51.100.{}", n + 1).parse().unwrap());
                f.port = 30000 + n;
                f
            })
            .collect();
        records.push(found(wrk, "worker", Mode::Serve, "192.0.2.41"));
        let mut seen = Seen::default();
        seen.set(
            &wrk,
            Spot {
                address: real_addr,
                port: 7620,
            },
        );
        for seed in 0..40u64 {
            let lookup = Lookup {
                store: &store,
                arch: std::env::consts::ARCH,
                seen: &seen,
                seed,
            };
            let search = xcom::discover::auto::match_found(&lookup, &records);
            let first = &search.candidates[0];
            assert_eq!(
                (first.addresses[0].as_str(), first.tls_port),
                ("192.0.2.41", Some(7620)),
                "seed {seed}: the remembered spot is not first"
            );
            let twice = search
                .candidates
                .iter()
                .filter(|c| c.addresses[0] == "192.0.2.41" && c.tls_port == Some(7620))
                .count();
            assert_eq!(twice, 1, "seed {seed}");
        }
    }

    /// No remembered spot yet, and forged records claim the real address with
    /// junk ports. The default port is exempt from the cap on an address.
    #[test]
    fn junk_ports_on_the_real_address_cannot_push_out_the_default_port() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let mut records: Vec<Found> = (0..60u16)
            .map(|n| {
                let mut f = found(wrk, &format!("f{n}"), Mode::Serve, "192.0.2.41");
                f.port = 30000 + n;
                f
            })
            .collect();
        records.push(found(wrk, "worker", Mode::Serve, "192.0.2.41"));
        for seed in 0..40u64 {
            let lookup = Lookup {
                store: &store,
                arch: std::env::consts::ARCH,
                seen: &Seen::default(),
                seed,
            };
            let search = xcom::discover::auto::match_found(&lookup, &records);
            assert!(
                search.candidates.iter().any(|c| c.tls_port == Some(7620)),
                "seed {seed}: the default port was dropped"
            );
        }
    }

    #[test]
    fn the_last_address_that_passed_the_handshake_is_tried_first() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let mut records: Vec<Found> = (0..30u8)
            .map(|n| found(wrk, &format!("f{n}"), Mode::Serve, &format!("10.0.0.{n}")))
            .collect();
        records.push(found(wrk, "worker", Mode::Serve, "192.0.2.41"));
        let mut seen = Seen::default();
        seen.set(
            &wrk,
            Spot {
                address: "192.0.2.41".into(),
                port: 7620,
            },
        );
        let search = match_with(&store, &records, &seen);
        assert_eq!(
            search.candidates[0].addresses,
            vec!["192.0.2.41".to_string()]
        );
        // Not announced: still tried, and first. A VPN carries no
        // announcement, and only a pinned handshake ever wrote the note.
        let mut elsewhere = Seen::default();
        elsewhere.set(
            &wrk,
            Spot {
                address: "192.0.2.99".into(),
                port: 7620,
            },
        );
        let search = match_with(&store, &records, &elsewhere);
        assert_eq!(search.candidates.len(), 32);
        assert_eq!(
            search.candidates[0].addresses,
            vec!["192.0.2.99".to_string()]
        );
    }

    #[test]
    fn with_no_record_a_worker_is_tried_where_it_was_last_reached_then_where_it_was_declared() {
        let wrk = id();
        let mut store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let declared = Spot::parse("lab-2.example.net:7621", 7620).unwrap();
        store.set_addresses(
            "worker",
            vec![declared, Spot::parse("[2001:db8::7]", 7620).unwrap()],
        );
        let mut seen = Seen::default();
        seen.set(&wrk, Spot::parse("192.0.2.10:7620", 7620).unwrap());
        let search = match_with(&store, &[], &seen);
        let tries: Vec<(String, Option<u16>)> = search
            .candidates
            .iter()
            .map(|c| (c.addresses[0].clone(), c.tls_port))
            .collect();
        assert_eq!(
            tries,
            vec![
                ("192.0.2.10".to_string(), Some(7620)),
                ("lab-2.example.net".to_string(), Some(7621)),
                ("2001:db8::7".to_string(), Some(7620)),
            ]
        );
        assert!(search.missing.is_empty(), "{search:?}");
        assert!(search
            .candidates
            .iter()
            .all(|c| c.device_id.as_deref() == Some(wrk.to_string().as_str())));
    }

    #[test]
    fn a_declared_address_that_is_also_announced_is_tried_once_before_the_records() {
        let wrk = id();
        let mut store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        store.set_addresses("worker", vec![Spot::parse("192.0.2.41", 7620).unwrap()]);
        let mut records: Vec<Found> = (0..30u8)
            .map(|n| found(wrk, &format!("f{n}"), Mode::Serve, &format!("10.0.0.{n}")))
            .collect();
        records.push(found(wrk, "worker", Mode::Serve, "192.0.2.41"));
        for seed in 0..20u64 {
            let lookup = Lookup {
                store: &store,
                arch: std::env::consts::ARCH,
                seen: &Seen::default(),
                seed,
            };
            let search = xcom::discover::auto::match_found(&lookup, &records);
            assert_eq!(
                search.candidates[0].addresses[0], "192.0.2.41",
                "seed {seed}"
            );
            let twice = search
                .candidates
                .iter()
                .filter(|c| c.addresses[0] == "192.0.2.41")
                .count();
            assert_eq!(twice, 1, "seed {seed}");
        }
    }

    #[test]
    fn a_record_of_another_architecture_does_not_hide_a_declared_address() {
        let wrk = id();
        let mut store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        store.set_addresses("worker", vec![Spot::parse("192.0.2.10", 7620).unwrap()]);
        let mut forged = found(wrk, "aaa", Mode::Serve, "192.0.2.66");
        forged.arch = "riscv64".into();
        let search = match_found(&store, &[forged]);
        assert!(search.other_arch.is_empty(), "{search:?}");
        assert_eq!(search.candidates.len(), 1);
        assert_eq!(search.candidates[0].addresses[0], "192.0.2.10");
    }

    #[test]
    fn one_address_announced_by_two_records_is_two_tries_with_their_own_ports() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let mut other = found(wrk, "other", Mode::Serve, "192.0.2.41");
        other.port = 7700;
        let one = found(wrk, "one", Mode::Serve, "192.0.2.41");
        let search = match_found(&store, &[one, other]);
        let mut ports: Vec<u16> = search
            .candidates
            .iter()
            .filter_map(|c| c.tls_port)
            .collect();
        ports.sort();
        assert_eq!(ports, vec![7620, 7700]);
    }

    #[test]
    fn an_unpaired_advertiser_is_never_a_candidate() {
        let (wrk, stranger) = (id(), id());
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let search = match_found(
            &store,
            &[
                found(stranger, "evil", Mode::Serve, "192.0.2.66"),
                found(wrk, "worker", Mode::Serve, "192.0.2.41"),
            ],
        );
        assert_eq!(search.candidates.len(), 1);
        assert_eq!(search.candidates[0].name, "worker");
        assert_eq!(search.ignored, vec![("evil".to_string(), stranger)]);
    }

    #[test]
    fn a_device_paired_only_as_a_home_or_in_a_pairing_window_is_not_a_worker() {
        let (mac, wrk) = (id(), id());
        let store = paired(&[
            (&mac, "mac", &[Role::Home]),
            (&wrk, "worker", &[Role::Worker]),
        ]);
        let search = match_found(
            &store,
            &[
                found(mac, "mac", Mode::Serve, "192.0.2.9"),
                found(wrk, "worker", Mode::Pair, "192.0.2.41"),
            ],
        );
        assert!(search.candidates.is_empty(), "{search:?}");
        assert_eq!(search.missing, vec!["worker".to_string()]);
    }

    #[test]
    fn a_paired_worker_that_does_not_answer_is_named_as_missing() {
        let wrk = id();
        let store = paired(&[(&wrk, "worker", &[Role::Worker])]);
        let search = match_found(&store, &[]);
        assert_eq!(search.missing, vec!["worker".to_string()]);
    }

    #[test]
    fn over_mdns_only_the_paired_advertiser_is_found_and_the_stranger_is_ignored() {
        let net = net(35302);
        let (good, stranger) = (serve_advert("worker", 7621), serve_advert("evil", 7622));
        let store = paired(&[(&good.id, "worker", &[Role::Worker])]);
        let _a = Advertiser::start(&net, &good).unwrap();
        let _b = Advertiser::start(&net, &stranger).unwrap();
        // Both are on the network.
        let seen = xcom::mdns::browse(
            &net,
            Duration::from_secs(5),
            Duration::from_millis(200),
            |f| f.len() == 2,
        )
        .unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        // Only the paired one is a candidate.
        let search = find(&net, &store, Duration::from_secs(2)).unwrap();
        assert_eq!(search.candidates.len(), 1, "{search:?}");
        assert_eq!(search.candidates[0].tls_port, Some(7621));
        assert_eq!(
            search.candidates[0].addresses,
            vec!["127.0.0.1".to_string()]
        );
        assert!(search.candidates.iter().all(|c| c.name != "evil"));
    }

    #[test]
    fn over_mdns_a_device_that_comes_back_on_another_port_and_address_is_found_again() {
        let net = net(35303);
        let first = serve_advert("worker", 7623);
        let store = paired(&[(&first.id, "worker", &[Role::Worker])]);
        let up = Advertiser::start(&net, &first).unwrap();
        let before = find(&net, &store, Duration::from_secs(2)).unwrap();
        assert_eq!(before.candidates[0].tls_port, Some(7623));
        drop(up);
        // The same device returns elsewhere: another port and, on a real LAN,
        // another address. Its ID is the same, so it is the same worker.
        let moved = Advert {
            port: 7624,
            ..first.clone()
        };
        let _up = Advertiser::start(&net, &moved).unwrap();
        let after = find(&net, &store, Duration::from_secs(2)).unwrap();
        assert_eq!(after.candidates.len(), 1, "{after:?}");
        assert_eq!(after.candidates[0].tls_port, Some(7624));
        assert_eq!(
            after.candidates[0].device_id,
            before.candidates[0].device_id
        );
    }

    #[test]
    fn over_mdns_a_device_that_changes_its_ip_address_is_found_at_the_new_one() {
        let net = net(35305);
        let (old, new): (std::net::IpAddr, std::net::IpAddr) =
            ("127.0.0.1".parse().unwrap(), "127.0.0.2".parse().unwrap());
        let before_move = Advert {
            address: Some(old),
            ..serve_advert("worker", 7625)
        };
        let store = paired(&[(&before_move.id, "worker", &[Role::Worker])]);
        let up = Advertiser::start(&net, &before_move).unwrap();
        let before = find(&net, &store, Duration::from_secs(2)).unwrap();
        assert_eq!(before.candidates[0].addresses, vec![old.to_string()]);
        drop(up);
        let after_move = Advert {
            address: Some(new),
            ..before_move.clone()
        };
        let _up = Advertiser::start(&net, &after_move).unwrap();
        let after = find(&net, &store, Duration::from_secs(2)).unwrap();
        assert_eq!(after.candidates.len(), 1, "{after:?}");
        assert_eq!(after.candidates[0].addresses, vec![new.to_string()]);
        assert_eq!(
            after.candidates[0].device_id,
            before.candidates[0].device_id
        );
    }

    /// A forged record can answer first, and a slow network can bring the real
    /// one late. Without a remembered address the search cannot tell which is
    /// which before a handshake, so it listens for its whole time.
    #[test]
    fn a_real_record_that_arrives_late_is_still_found_when_a_forged_one_answered_first() {
        let net = net(35309);
        let real = serve_advert("worker", 7631);
        let forged = Advert {
            port: 7632,
            name: "aaa".into(),
            ..real.clone()
        };
        let store = paired(&[(&real.id, "worker", &[Role::Worker])]);
        let _forged = Advertiser::start(&net, &forged).unwrap();
        let late = {
            let (net, real) = (net.clone(), real.clone());
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(900));
                Advertiser::start(&net, &real).unwrap()
            })
        };
        let search = find(&net, &store, Duration::from_secs(3)).unwrap();
        let _up = late.join().unwrap();
        let ports: Vec<u16> = search
            .candidates
            .iter()
            .filter_map(|c| c.tls_port)
            .collect();
        assert!(
            ports.contains(&7631),
            "the real record never made the list: {ports:?}"
        );
    }

    #[test]
    fn a_search_with_nothing_paired_does_not_wait() {
        let net = net(35304);
        let started = std::time::Instant::now();
        let search = find(&net, &TrustStore::default(), Duration::from_secs(5)).unwrap();
        assert!(search.candidates.is_empty());
        assert!(started.elapsed() < Duration::from_secs(1));
        let _ = Network::standard();
    }
}
