//! What a pairing writes to the trust store: the other machine, under the
//! role that is the opposite of this machine's own.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;

use crate::device::DeviceId;
use crate::trust::{Added, Made, Peer, Role, TrustStore};

/// The other machine, as the pairing met it.
#[derive(Debug)]
pub struct Met {
    pub id: DeviceId,
    /// How it called itself.
    pub offered_name: String,
    /// How this machine's person wants it called, from `--name`.
    pub chosen_name: Option<String>,
    /// The role this machine plays. The other machine gets the opposite.
    pub my_role: Role,
    /// How the pairing was done, and when.
    pub made: Made,
}

pub fn role_of_peer(my_role: Role) -> Role {
    match my_role {
        Role::Home => Role::Worker,
        Role::Worker => Role::Home,
    }
}

/// The entry the pairing would write. A device already paired keeps its name
/// and gains the role, so pairing the other way round later adds to the
/// first pairing and does not replace it. Fails, with the fix, when the name
/// belongs to another device: that is checked before the person is asked.
pub fn plan(store: &TrustStore, met: &Met) -> Result<Peer> {
    let existing = store.find(&met.id);
    let name = match (&met.chosen_name, existing) {
        (Some(chosen), _) => chosen.clone(),
        (None, Some(known)) => known.name.clone(),
        (None, None) => met.offered_name.clone(),
    };
    let mut roles: BTreeSet<Role> = existing.map(|p| p.roles.clone()).unwrap_or_default();
    roles.insert(role_of_peer(met.my_role));
    let peer = Peer {
        id: met.id,
        name,
        roles,
        made: Some(met.made),
    };
    store.clone().add(peer.clone()).map_err(|e| {
        anyhow::anyhow!("{e}. Nothing was paired; run again with --name NAME to pick another")
    })?;
    Ok(peer)
}

/// Writes the pairing under the store's lock, so two pairings at once do
/// not lose each other.
pub fn record(path: &Path, met: &Met) -> Result<(Peer, Added)> {
    TrustStore::update(path, |store| {
        let peer = plan(store, met)?;
        let added = store.add(peer.clone())?;
        Ok::<_, anyhow::Error>((peer, added))
    })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::DeviceKey;
    use crate::trust::How;

    fn met(name: &str, my_role: Role) -> Met {
        Met {
            id: DeviceKey::generate().unwrap().id(),
            offered_name: name.into(),
            chosen_name: None,
            my_role,
            made: Made::now(How::Code),
        }
    }

    #[test]
    fn the_other_machine_gets_the_opposite_role() {
        let store = TrustStore::default();
        let worker = plan(&store, &met("worker", Role::Home)).unwrap();
        assert_eq!(worker.roles, [Role::Worker].into());
        let home = plan(&store, &met("mac", Role::Worker)).unwrap();
        assert_eq!(home.roles, [Role::Home].into());
    }

    #[test]
    fn pairing_a_known_device_again_adds_the_role_and_keeps_the_name() {
        let dir = crate::private_dir::PrivateDir::create("pair-store").unwrap();
        let path = dir.path().join("trust");
        let first = met("worker", Role::Home);
        record(&path, &first).unwrap();
        let again = Met {
            id: first.id,
            offered_name: "other-name".into(),
            chosen_name: None,
            my_role: Role::Worker,
            made: Made::now(How::Code),
        };
        let (peer, added) = record(&path, &again).unwrap();
        assert_eq!(added, Added::Changed);
        assert_eq!(peer.name, "worker");
        assert_eq!(peer.roles, [Role::Home, Role::Worker].into());
        let (_, added) = record(&path, &again).unwrap();
        assert_eq!(added, Added::Unchanged);
    }

    #[test]
    fn a_name_that_belongs_to_another_device_is_refused_with_the_fix() {
        let dir = crate::private_dir::PrivateDir::create("pair-store").unwrap();
        let path = dir.path().join("trust");
        record(&path, &met("worker", Role::Home)).unwrap();
        let err = record(&path, &met("worker", Role::Home)).unwrap_err();
        assert!(format!("{err:#}").contains("--name"), "{err:#}");
        let mut renamed = met("worker", Role::Home);
        renamed.chosen_name = Some("worker-2".into());
        assert_eq!(record(&path, &renamed).unwrap().0.name, "worker-2");
    }
}
