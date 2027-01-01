//! A release owns only distribution. The original service IDs remain the
//! authority for runtime grants, leased UI, checkpoints and audit history.
use super::*;
use crate::agipkg::automations::{COMPONENTS, ID};

impl PluginManager {
    pub(in crate::lifecycle::install) fn check_missing_automation(
        &self,
        id: &str,
    ) -> Result<(), String> {
        if id == ID
            && COMPONENTS.iter().any(|component| {
                self.manifest_for(component).is_some() || self.parallel_entry(component).is_some()
            })
        {
            return Err(
                "Adopting existing automation components requires an explicit installation".into(),
            );
        }
        Ok(())
    }

    async fn open_component(
        &self,
        archive: &agipkg::VerifiedPackage,
        id: &str,
        signer: &str,
        next: &InstalledVersionsLedger,
        rollback: bool,
    ) -> Result<
        (
            tempfile::TempDir,
            PluginManifestV2,
            agipkg::PackageTrust,
            String,
        ),
        String,
    > {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let digest = agipkg::automations::extract(archive, dir.path(), id)?;
        let (manifest, trust) = self.authorize_install(dir.path(), None, false, false, Some(id))?;
        if !trust.trusted
            || trust.signer_key_id.as_deref() != Some(signer)
            || self.evaluate_manifest_compat(&manifest).state == CompatibilityState::Incompatible
        {
            return Err(format!(
                "incompatible or untrusted automation component {id}"
            ));
        }
        verify_package_entries(dir.path(), &manifest)?;
        self.validate_package_runtime(dir.path(), &manifest).await?;
        self.check_release_transition(&manifest, None)?;
        if let Some(current) = next.packages.get(id) {
            if !next.parallel.contains_key(id) || self.disk_package_for(id).is_none() {
                return Err(format!("repair {id} before migrating to automations"));
            }
            self.open_artifact(id, current)?;
            check_transition(current, signer, &manifest.version, &digest, rollback)?;
        } else if next.packages.contains_key(ID)
            || self.manifest_for(id).is_some()
            || self
                .installed_dir
                .join(id)
                .try_exists()
                .map_err(|e| e.to_string())?
        {
            return Err(format!("conflicting automation installation for {id}"));
        }
        Ok((dir, manifest, trust, digest))
    }

    /// No code activation, config migration, grant writes or journal changes.
    pub(crate) async fn inspect_components(
        &self,
        dir: &Path,
        signer: Option<&str>,
        bootstrap: bool,
    ) -> Result<(String, Vec<PluginManifestV2>), String> {
        let signer = signer.ok_or("unsigned automations release")?;
        let digest = compute_dir_sha256(dir)?;
        let archive = agipkg::automations::open(dir, &self.profile_dir, &digest, signer)?;
        let ledger = self
            .ledger
            .read()
            .map_err(|_| "package ledger unavailable")?
            .clone();
        if let Some(current) = ledger.packages.get(ID) {
            check_transition(current, signer, &archive.manifest.version, &digest, false)?;
        }
        let patch = self
            .patch
            .read()
            .map_err(|_| "profile patch unavailable")?
            .clone();
        let mut report = Vec::new();
        let mut components = Vec::new();
        for id in COMPONENTS {
            let (_, manifest, _, _) = self
                .open_component(&archive, id, signer, &ledger, false)
                .await?;
            let previous = self.manifest_for(id);
            let enabled = previous.is_some() && patch.is_enabled(id, true);
            let state = if let Some(old) = &previous {
                let grants = patch.granted_permissions_for(id, &old.permissions.required);
                if manifest
                    .permissions
                    .required
                    .iter()
                    .any(|p| !grants.iter().any(|g| permission_matches(g, p)))
                {
                    return Err(format!("{id} requires additional permissions"));
                }
                if enabled {
                    "stays enabled / 保持启用"
                } else {
                    "stays disabled / 保持停用"
                }
            } else {
                "installed disabled / 安装后停用"
            };
            if enabled {
                self.validate_parallel_imports(&manifest)?;
            }
            // Bootstrap validates new components against the ordered batch before
            // enqueuing anything. Existing installations never rely on a future provider.
            if !bootstrap || previous.is_some() {
                self.validate_release_dependencies(&manifest, enabled, None)?;
            }
            report.push(format!(
                "{id} v{} ({state})\nRequired permissions / 必需权限\n  {}",
                manifest.version,
                manifest.permissions.required.join("\n  ")
            ));
            components.push(manifest);
        }
        Ok((report.join("\n\n"), components))
    }

    /// Called only under the install profile lock. The archive's own previous
    /// slot is the only authorized source of a component downgrade.
    pub(super) async fn prepare_components(
        &self,
        outer: &Candidate<'_>,
        tx: &mut PatchTransaction,
        next: &mut InstalledVersionsLedger,
        ctx: &TaskContext,
    ) -> Result<Vec<Prepared>, String> {
        if !outer.trust.trusted || outer.repair.is_some() {
            return Err("automations requires a trusted signed release".into());
        }
        let signer = outer
            .trust
            .signer_key_id
            .as_deref()
            .ok_or("unsigned automations release")?;
        let archive =
            agipkg::automations::open(outer.staging_dir, &self.profile_dir, &outer.sha256, signer)?;
        if let Some(current) = next.packages.get(ID) {
            check_transition(
                current,
                signer,
                &outer.manifest.version,
                &outer.sha256,
                outer.rollback,
            )?;
        }
        let mut rows = Vec::new();
        for id in COMPONENTS {
            ctx.check_cancelled()?;
            let (dir, manifest, trust, digest) = self
                .open_component(&archive, id, signer, next, outer.rollback)
                .await?;
            // The envelope and both signed children have been reverified.
            // An already managed, byte-identical sibling is not a release:
            // keep its activation, revision, previous slot and grants intact.
            // Adoption still changes ownership even when the digest matches.
            if next.packages.get(id).is_some_and(|record| {
                record.source == agipkg::automations::SOURCE && record.sha256 == digest
            }) {
                continue;
            }
            if !next.packages.contains_key(id) {
                // Taking over an installation must not switch on a new service.
                tx.next.set_enabled(id, false, true);
            }
            let intent = self
                .install_intent(&manifest, &mut tx.next, &[], None, None)
                .await?;
            let binding = trust.binding(dir.path())?;
            let component = Candidate {
                seed_installation: None,
                rollback: outer.rollback,
                repair: None,
                manifest,
                source: agipkg::automations::SOURCE,
                staging_dir: dir.path(),
                trust,
                sha256: digest,
                intent,
                approved: &[],
                package_binding: Some(binding),
            };
            rows.push(self.prepare_release(ctx, tx, next, component).await?);
        }
        Ok(rows)
    }
}

fn check_transition(
    current: &InstalledVersionRecord,
    signer: &str,
    version: &str,
    digest: &str,
    rollback: bool,
) -> Result<(), String> {
    if current
        .package_trust
        .as_ref()
        .and_then(|t| t.signer_key_id.as_deref())
        != Some(signer)
    {
        return Err("automations requires the original component publisher".into());
    }
    let before = semver::Version::parse(&current.version).map_err(|e| e.to_string())?;
    let after = semver::Version::parse(version).map_err(|e| e.to_string())?;
    if (!rollback && after < before) || (after == before && digest != current.sha256) {
        return Err(format!(
            "automation release version conflict for {}",
            current.plugin_id
        ));
    }
    Ok(())
}
