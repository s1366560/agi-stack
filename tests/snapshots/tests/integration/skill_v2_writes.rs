use super::*;

async fn workspace_token(kernel: &HostKernel) -> String {
    let response = http_response(kernel, "GET", "/skills", None).await;
    assert_eq!(response.status, 200);
    let scan: Value = serde_json::from_str(&response.headers["x-agistack-skills-scan"]).unwrap();
    scan["workspace_token"]
        .as_str()
        .expect("writable primary")
        .into()
}

#[tokio::test]
async fn delayed_create_cannot_follow_a_workspace_switch() {
    let tmp = tempdir().unwrap();
    let a = tmp.path().canonicalize().unwrap();
    let b = a.join("other");
    std::fs::create_dir(&b).unwrap();
    let kernel = HostKernel::new("desktop");
    let plugin = SkillsRulesPlugin::new(
        a.clone(),
        Arc::new(agistack_guest_adapters::workspace_sync::WorkspaceAdapter),
    );
    kernel
        .mount_plugin(Arc::new(plugin), None, None)
        .await
        .unwrap();
    let old = workspace_token(&kernel).await;
    assert!(!old.contains(a.to_str().unwrap()));
    let markdown = "---\nname: delayed\ndescription: Test\n---\ntext";
    let create = |token: &str| {
        json!({
            "operation":"create", "name":"delayed", "markdown":markdown, "workspace_token":token,
        })
    };
    let delayed = create(&old);
    kernel
        .events()
        .publish(EventEnvelope::new(
            agistack_harness::event_contracts::TOPIC_WORKSPACE_SWITCHED,
            agistack_dev_workspace_contracts::DEV_WORKSPACE_PLUGIN_ID,
            &PrincipalContext::local_desktop(),
            json!({"root": b, "roots":[b,a]}),
        ))
        .await;
    let current = workspace_token(&kernel).await;
    assert_ne!(current, old);
    for body in [delayed, json!({"name":"delayed","content":markdown})] {
        let (status, _) = http_call(&kernel, "POST", "/skills", Some(body)).await;
        assert_eq!(status, 409);
        assert!(!a.join(".agents").exists());
        assert!(!b.join(".agents").exists());
    }
    let (status, _) = http_call(&kernel, "POST", "/skills", Some(create(&current))).await;
    assert_eq!(status, 200);
    assert_eq!(
        std::fs::read_to_string(b.join(".agents/skills/delayed/SKILL.md")).unwrap(),
        markdown
    );
    kernel.dispose().await;
}

#[tokio::test]
async fn skill_creates_never_replace_and_edits_require_current_file_version() {
    let tmp = tempdir().unwrap();
    let ws = tmp.path().canonicalize().unwrap();
    let kernel = HostKernel::new("desktop");
    let plugin = SkillsRulesPlugin::new(
        ws.clone(),
        Arc::new(agistack_guest_adapters::workspace_sync::WorkspaceAdapter),
    );
    kernel
        .mount_plugin(Arc::new(plugin), None, None)
        .await
        .unwrap();

    let name = "write-check";
    let saved = ws.join(".agents/skills/write-check/SKILL.md");
    let raw = |body: &str| format!("---\nname: {name}\ndescription: Tests\n---\n{body}");
    let create = json!({"operation":"create", "name":name, "markdown":raw("first"), "workspace_token":workspace_token(&kernel).await});
    let (status, created) = http_call(&kernel, "POST", "/skills", Some(create.clone())).await;
    assert_eq!(status, 200, "{created}");
    let version = created["file_version"].as_str().unwrap();
    for request in [
        create,
        json!({"name":name,"content":raw("legacy create")}),
        json!({"name":name,"content":raw("legacy edit"),"expected_revision":created["revision"]}),
    ] {
        let (status, _) = http_call(&kernel, "POST", "/skills", Some(request)).await;
        assert_eq!(status, 409);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), raw("first"));
    }
    let edit = |version: &str| {
        json!({
            "operation":"edit", "name":name, "markdown":raw("second"),"expected_file_version":version,
        })
    };
    let (status, updated) = http_call(&kernel, "POST", "/skills", Some(edit(version))).await;
    assert_eq!(status, 200, "{updated}");
    assert_eq!(updated["revision"], created["revision"]);
    let new_version = updated["file_version"].as_str().unwrap();
    assert_ne!(version, new_version);
    assert_eq!(std::fs::read_to_string(&saved).unwrap(), raw("second"));
    std::fs::write(&saved, raw("external")).unwrap();
    for stale in [version, new_version] {
        let (status, _) = http_call(&kernel, "POST", "/skills", Some(edit(stale))).await;
        assert_eq!(status, 409);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), raw("external"));
    }
    std::fs::remove_file(&saved).unwrap();
    let (status, _) = http_call(&kernel, "POST", "/skills", Some(edit(new_version))).await;
    assert_eq!(status, 409);
    assert!(!saved.exists());
    let stale =
        json!({"name":name,"content":raw("old editor"),"expected_revision":created["revision"]});
    let (status, _) = http_call(&kernel, "POST", "/skills", Some(stale)).await;
    assert_eq!(status, 409);
    assert!(!saved.exists());
    kernel.dispose().await;
}

#[tokio::test]
async fn same_name_legacy_and_flat_skills_cannot_be_shadowed_by_workspace_writes() {
    let tmp = tempdir().unwrap();
    let ws = tmp.path().canonicalize().unwrap();
    let kernel = HostKernel::new("desktop");
    let plugin = SkillsRulesPlugin::new(
        ws.clone(),
        Arc::new(agistack_guest_adapters::workspace_sync::WorkspaceAdapter),
    );
    kernel
        .mount_plugin(Arc::new(plugin), None, None)
        .await
        .unwrap();
    for (name, path) in [
        ("old-skill", ".agistack/skills/old-skill/SKILL.md"),
        ("dsh-skill", ".dsh/skills/dsh-skill/SKILL.md"),
        ("flat-skill", ".agents/skills/flat-skill.md"),
        ("alias-skill", ".agents/skills/unrelated/SKILL.md"),
    ] {
        let file = ws.join(path);
        let original = format!("---\nname: {name}\ndescription: Tests\n---\noriginal");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, &original).unwrap();
        let (status, detail) = http_call(&kernel, "GET", &format!("/skills/{name}"), None).await;
        assert_eq!(status, 200, "{detail}");
        assert_eq!(detail["editable"], false);
        assert!(detail.get("file_version").is_none());
        let payload = json!({"operation":"create","name":name,"markdown":format!("{original} changed"),
            "workspace_token":workspace_token(&kernel).await});
        let (status, _) = http_call(&kernel, "POST", "/skills", Some(payload)).await;
        assert_eq!(status, 409);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
        assert!(!ws
            .join(".agents/skills")
            .join(name)
            .join("SKILL.md")
            .exists());
    }
    kernel.dispose().await;
}
