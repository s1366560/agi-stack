use super::*;

#[test]
fn retired_catalog_cannot_reenable_a_disabled_skill() {
    let previous = SkillCatalog::new();
    let current = SkillCatalog {
        overrides: previous.overrides.clone(),
        ..SkillCatalog::new()
    };
    assert!(current.set_override("review", false, || true));
    assert!(!previous.set_override("review", true, || false));
    assert_eq!(
        current
            .overrides
            .snapshot_for_tenant("default")
            .toggles
            .get("review"),
        Some(&false)
    );
}

#[test]
fn discovers_multi_root_directory_and_flat_md_with_precedence() {
    let tmp = std::env::temp_dir().join(format!("agistack-skill-v2-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(tmp.join(".agistack/skills/overlap")).unwrap();
    std::fs::create_dir_all(tmp.join(".agents/skills/overlap")).unwrap();
    std::fs::create_dir_all(tmp.join(".agents/skills/rust-perf/references")).unwrap();
    std::fs::write(
        tmp.join(".agistack/skills/overlap/SKILL.md"),
        "---\nname: overlap\ndescription: Agistack wins\n---\nAgistack body",
    )
    .unwrap();
    std::fs::write(
        tmp.join(".agents/skills/overlap/SKILL.md"),
        "---\nname: overlap\ndescription: Agents loses\n---\nAgents body",
    )
    .unwrap();
    std::fs::write(
        tmp.join(".agents/skills/rust-perf/SKILL.md"),
        "---\nname: rust-perf\ndescription: Profile Rust\n---\nUse cargo bench.",
    )
    .unwrap();
    std::fs::write(
        tmp.join(".agents/skills/rust-perf/references/checklist.txt"),
        "Measure first.",
    )
    .unwrap();
    std::fs::write(
        tmp.join(".agents/skills/quick-note.md"),
        "---\nname: quick-note\ndescription: Flat markdown skill\n---\nFlat body",
    )
    .unwrap();
    std::fs::write(
        tmp.join(".agents/skills/bad-legacy.md"),
        "---\nname: bad-legacy\ndescription: Bad\ndisableModelInvocation: true\n---\nNope",
    )
    .unwrap();

    let catalog = SkillCatalog::discover(&tmp, None);
    let list = catalog.list();
    assert_eq!(list.len(), 3);
    let overlap = list.iter().find(|s| s.name == "overlap").unwrap();
    assert_eq!(overlap.description, "Agistack wins");
    assert!(list.iter().any(|s| s.name == "quick-note"));
    assert!(!list.iter().any(|s| s.name == "bad-legacy"));

    // Lazy resources: empty on list, populated on load_detail.
    let perf_summary = list.iter().find(|s| s.name == "rust-perf").unwrap();
    assert!(perf_summary.resources.is_empty());
    let perf_detail = catalog.load_detail("rust-perf", 1).unwrap();
    assert_eq!(
        perf_detail.summary.resources,
        vec!["references/checklist.txt".to_string()]
    );

    let xml = catalog.load_skill_xml("rust-perf").unwrap();
    assert!(xml.contains("<skill_content name=\"rust-perf\">"));
    assert!(xml.contains("Use cargo bench."));
    assert!(xml.contains("Base directory for this skill:"));
    assert!(catalog
        .load_skill_xml("quick-note")
        .unwrap()
        .contains("Flat body"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn disable_model_invocation_blocks_skill_tool_but_allows_user_invocation() {
    let tmp = std::env::temp_dir().join(format!("agistack-skill-inv-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(tmp.join(".agents/skills/deploy-prod")).unwrap();
    std::fs::write(
        tmp.join(".agents/skills/deploy-prod/SKILL.md"),
        "---\nname: deploy-prod\ndescription: Production deploy\ndisable-model-invocation: true\n---\nRun release checklist",
    )
    .unwrap();

    let catalog = SkillCatalog::discover(&tmp, None);
    let err = catalog.load_skill_xml("deploy-prod").unwrap_err();
    assert!(err.to_string().contains("SKILL_MODEL_INVOCATION_DISABLED"));
    let user_def = catalog
        .load_fresh_definition("deploy-prod", false, true)
        .unwrap();
    assert!(user_def.content.contains("Run release checklist"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn cloud_profile_never_loads_host_user_home_skills() {
    let tmp = std::env::temp_dir().join(format!("agistack-skill-cloud-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(tmp.join(".agents/skills/ws-only")).unwrap();
    std::fs::write(
        tmp.join(".agents/skills/ws-only/SKILL.md"),
        "---\nname: ws-only\ndescription: Workspace skill\n---\nHello",
    )
    .unwrap();
    let catalog = SkillCatalog::for_profile(&tmp, true);
    let list = catalog.list();
    assert!(list.iter().all(|s| !s.source_scope.starts_with("user")));
    assert!(list.iter().any(|s| s.name == "ws-only"));
    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn multi_folder_skills_discover_all_roots_with_primary_precedence() {
    let base = std::env::temp_dir().join(format!("agistack-skill-multi-{}", uuid::Uuid::new_v4()));
    let primary = base.join("primary");
    let extra = base.join("extra");
    std::fs::create_dir_all(primary.join(".agents/skills/shared")).unwrap();
    std::fs::create_dir_all(extra.join(".agents/skills/shared")).unwrap();
    std::fs::create_dir_all(extra.join(".agents/skills/extra-only")).unwrap();

    std::fs::write(
        primary.join(".agents/skills/shared/SKILL.md"),
        "---\nname: shared\ndescription: Primary version\n---\nPrimary instructions",
    )
    .unwrap();
    std::fs::write(
        extra.join(".agents/skills/shared/SKILL.md"),
        "---\nname: shared\ndescription: Extra version\n---\nExtra instructions",
    )
    .unwrap();
    std::fs::write(
        extra.join(".agents/skills/extra-only/SKILL.md"),
        "---\nname: extra-only\ndescription: From secondary folder\n---\nSecondary instructions",
    )
    .unwrap();

    let catalog = SkillCatalog::discover(&primary, None);
    catalog.set_workspace_roots(&[primary.clone(), extra.clone()]);

    let primary_view = catalog.scoped_to(std::slice::from_ref(&primary));
    assert!(primary_view.load_skill_xml("extra-only").is_err());
    let extra_view = catalog.scoped_to(std::slice::from_ref(&extra));
    assert!(extra_view
        .load_skill_xml("shared")
        .unwrap()
        .contains("Extra instructions"));
    let names: Vec<String> = catalog.list().into_iter().map(|s| s.name).collect();
    assert!(names.contains(&"shared".to_string()));
    assert!(names.contains(&"extra-only".to_string()));
    assert!(catalog
        .load_skill_xml("shared")
        .unwrap()
        .contains("Primary instructions"));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn set_cloud_mode_prunes_user_roots_and_page_emits_scan_diagnostics_header() {
    let base = std::env::temp_dir().join(format!("agistack-skill-diag-{}", uuid::Uuid::new_v4()));
    let user_dir = base.join("user-skills");
    let ws = base.join("ws");
    std::fs::create_dir_all(user_dir.join("home-only")).unwrap();
    std::fs::write(
        user_dir.join("home-only/SKILL.md"),
        "---\nname: home-only\ndescription: User skill\n---\nUser instructions",
    )
    .unwrap();
    std::fs::create_dir_all(ws.join(".agents/skills/good-skill")).unwrap();
    std::fs::write(
        ws.join(".agents/skills/good-skill/SKILL.md"),
        "---\nname: good-skill\ndescription: Valid\n---\nBody",
    )
    .unwrap();
    std::fs::create_dir_all(ws.join(".agents/skills/bad-skill")).unwrap();
    std::fs::write(
        ws.join(".agents/skills/bad-skill/SKILL.md"),
        "---\nname: INVALID_UPPER\ndescription: Broken\n---\nBody",
    )
    .unwrap();

    let catalog = SkillCatalog::discover(&ws, Some(&user_dir));
    assert!(catalog.list().iter().any(|s| s.name == "home-only"));
    catalog.set_cloud_mode(true);
    assert!(catalog.list().iter().all(|s| s.name != "home-only"));

    let mut req = PluginHttpRequest {
        method: "GET".into(),
        plugin_id: "agistack.skills-rules".into(),
        relative_path: "/skills".into(),
        full_path: "/api/v1/p/agistack.skills-rules/skills".into(),
        path_params: BTreeMap::new(),
        query: BTreeMap::new(),
        headers: BTreeMap::new(),
        body: Vec::new(),
        principal: agistack_plugin_sdk::native::PrincipalContext::system(),
        trace_id: "diag-test".into(),
    };
    let resp = catalog.page(&req, 1, None, true);
    assert_eq!(resp.status, 200);
    let scan_hdr = resp
        .headers
        .get("x-agistack-skills-scan")
        .expect("x-agistack-skills-scan header must be present");
    let parsed: serde_json::Value = serde_json::from_str(scan_hdr).unwrap();
    assert_eq!(parsed["invalid_frontmatter"], 1);
    assert_eq!(parsed["can_manage"], true);
    req.principal = agistack_plugin_sdk::native::PrincipalContext::anonymous("tenant");
    let resp = catalog.page(&req, 2, Some("stale".into()), true);
    let read_only: serde_json::Value =
        serde_json::from_str(&resp.headers["x-agistack-skills-scan"]).unwrap();
    assert_eq!(read_only["can_manage"], false);
    assert!(read_only.get("workspace_token").is_none());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_failed_fresh_read_never_issues_a_writable_file_version() {
    let ws = std::env::temp_dir().join(format!("skill-read-{}", uuid::Uuid::new_v4()));
    let dir = ws.join(".agents/skills/read-check");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("SKILL.md");
    let raw = "---\nname: read-check\ndescription: Check\n---\noriginal";
    std::fs::write(&file, raw).unwrap();
    let catalog = SkillCatalog::discover(&ws, None);
    assert!(catalog
        .load_detail("read-check", 1)
        .unwrap()
        .file_version
        .is_some());
    std::fs::remove_file(file).unwrap();
    let detail = catalog.load_detail("read-check", 1).unwrap();
    assert_eq!(detail.content, raw);
    assert!(!detail.editable);
    assert!(detail.file_version.is_none());
    std::fs::remove_dir_all(ws).unwrap();
}
