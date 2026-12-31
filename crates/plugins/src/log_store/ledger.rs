//! The disk index contains a single row per installation. Exact member IDs
//! remain the authority for versions, parallel releases, grants and data.
//! Patch rows and per-plugin storage never move, even during rollback.

use super::{InstalledVersionRecord, ParallelRelease, PendingSeedRetirement, RetiredInstallation};
use crate::agipkg::PackageTrust;
use agistack_runtime::{plugin_owner, PLUGIN_FAMILIES};
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use std::{collections::BTreeMap, fmt, marker::PhantomData};

mod migration;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Default)]
enum Snapshot {
    #[default]
    Ready,
    Legacy(String),
    Invalid(String),
}

#[derive(Debug, Clone, Default)]
pub struct InstalledVersionsLedger {
    /// Exact-scope lookup indexes. Neither a missing owner nor a missing
    /// sibling becomes installed just because the group exists on disk.
    pub packages: BTreeMap<String, InstalledVersionRecord>,
    pub parallel: BTreeMap<String, ParallelRelease>,
    pub retired: BTreeMap<String, RetiredInstallation>,
    /// Retry a Cloud seed retirement before claiming another installation.
    pub pending_seed_retirement: Option<PendingSeedRetirement>,
    snapshot: Snapshot,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Disk {
    #[serde(deserialize_with = "unique")]
    packages: BTreeMap<String, Entry>,
    #[serde(
        default,
        deserialize_with = "unique",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    parallel: BTreeMap<String, ParallelRelease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_seed_retirement: Option<PendingSeedRetirement>,
    #[serde(
        default,
        deserialize_with = "unique",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    retired: BTreeMap<String, RetiredInstallation>,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Entry {
    Group {
        #[serde(deserialize_with = "unique")]
        components: BTreeMap<String, Component>,
    },
    Single(InstalledVersionRecord),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Component {
    #[serde(flatten)]
    record: InstalledVersionRecord,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parallel: Option<ParallelRelease>,
}

// Unknown fields must never be silently dropped during a reversible rewrite.
// Keep this restriction local to the ledger, not the package trust API.
pub(super) fn trust<'de, D: Deserializer<'de>>(d: D) -> Result<Option<PackageTrust>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Strict {
        #[serde(flatten)]
        value: PackageTrust,
    }
    Ok(Option::<Strict>::deserialize(d)?.map(|item| item.value))
}

// A BTreeMap alone would silently prefer the last version for a duplicate ID.
fn unique<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, T>, D::Error> {
    struct Unique<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Unique<T> {
        type Value = BTreeMap<String, T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("unique installation or component IDs")
        }

        fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some((id, entry)) = map.next_entry()? {
                if entries.insert(id, entry).is_some() {
                    return Err(de::Error::custom("duplicate installed plugin ID"));
                }
            }
            Ok(entries)
        }
    }
    d.deserialize_map(Unique(PhantomData))
}

fn grouped(id: &str) -> bool {
    PLUGIN_FAMILIES.iter().any(|family| family.contains(&id))
}

impl InstalledVersionsLedger {
    fn validate(&self) -> Result<(), &'static str> {
        if self
            .packages
            .iter()
            .any(|(id, record)| id.is_empty() || record.plugin_id != *id)
        {
            return Err("installed package ID mismatch");
        }
        if self
            .retired
            .keys()
            .any(|id| !agistack_runtime::is_valid_plugin_id(id) || self.packages.contains_key(id))
        {
            return Err("invalid or conflicting retired installation");
        }
        for (id, release) in &self.parallel {
            if !self.packages.contains_key(id)
                || release
                    .previous
                    .as_ref()
                    .is_some_and(|old| old.plugin_id != *id)
            {
                return Err("unmatched parallel installation");
            }
        }
        Ok(())
    }

    fn disk(&self, rollback: bool) -> Result<Disk, &'static str> {
        if matches!(self.snapshot, Snapshot::Invalid(_)) {
            return Err("cannot overwrite an unreadable installation ledger");
        }
        self.validate()?;
        let mut packages = BTreeMap::new();
        let mut parallel = self.parallel.clone();
        for (id, record) in &self.packages {
            if rollback || !grouped(id) {
                packages.insert(id.clone(), Entry::Single(record.clone()));
                continue;
            }
            let entry = packages
                .entry(plugin_owner(id).into())
                .or_insert_with(|| Entry::Group {
                    components: BTreeMap::new(),
                });
            let Entry::Group { components } = entry else {
                return Err("installation owner conflict");
            };
            components.insert(
                id.clone(),
                Component {
                    record: record.clone(),
                    parallel: parallel.remove(id),
                },
            );
        }
        Ok(Disk {
            packages,
            parallel,
            pending_seed_retirement: self.pending_seed_retirement.clone(),
            retired: self.retired.clone(),
        })
    }
}

impl Disk {
    /// A single atomic writer emits just one layout. Reject mixed rows, even
    /// across different groups, instead of guessing which source is current.
    fn decode(self) -> Result<(InstalledVersionsLedger, bool), &'static str> {
        let mut ledger = InstalledVersionsLedger {
            parallel: self.parallel,
            pending_seed_retirement: self.pending_seed_retirement,
            retired: self.retired,
            ..Default::default()
        };
        let mut nested = false;
        let mut flat = false;
        for (root, entry) in self.packages {
            match entry {
                Entry::Single(record) => {
                    flat |= grouped(&root);
                    ledger.packages.insert(root, record);
                }
                Entry::Group { components } => {
                    nested = true;
                    if components.is_empty() || !grouped(&root) || plugin_owner(&root) != root {
                        return Err("invalid installation owner");
                    }
                    for (id, component) in components {
                        if plugin_owner(&id) != root || ledger.parallel.contains_key(&id) {
                            return Err("conflicting installation component");
                        }
                        if let Some(release) = component.parallel {
                            ledger.parallel.insert(id.clone(), release);
                        }
                        ledger.packages.insert(id, component.record);
                    }
                }
            }
        }
        if flat && nested {
            return Err("mixed flat and grouped installation records");
        }
        ledger.validate()?;
        Ok((ledger, flat))
    }
}

impl Serialize for InstalledVersionsLedger {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if matches!(self.snapshot, Snapshot::Legacy(_)) {
            return Err(serde::ser::Error::custom(
                "installation ledger needs locked migration",
            ));
        }
        self.disk(false)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for InstalledVersionsLedger {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Disk::deserialize(d)?
            .decode()
            .map(|(ledger, _)| ledger)
            .map_err(de::Error::custom)
    }
}
