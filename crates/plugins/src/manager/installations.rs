use super::Installations;

#[test]
fn eight_components_occupy_three_installations_without_aliasing_authority() {
    let mut store: Installations<_> = Installations::default();
    let groups = agistack_runtime::PLUGIN_FAMILIES;
    for &group in groups {
        for &id in group.iter().rev() {
            assert!(!store.contains_key(group[0]));
            store.insert(id.into(), id);
        }
    }
    assert_eq!(store.len(), 3);
    assert_eq!(store.iter().count(), 8);
    for &group in groups {
        store.remove(group[0]);
        assert!(!store.contains_key(group[0]));
        for &id in &group[1..] {
            assert_eq!(store.get(id), Some(&id));
        }
    }
    assert_eq!(store.len(), 3);
    for &group in groups {
        for &id in &group[1..] {
            store.remove(id);
        }
    }
    assert_eq!(store.len(), 0);
}

#[test]
fn exact_scope_only_and_replacing_one_component_preserves_siblings() {
    let mut store: Installations<_> = Installations::default();
    store.insert("agistack.agent-runtime".into(), 1);
    store.insert("agistack.deliverables".into(), 2);
    store.insert("agistack.deliverables.extra".into(), 3);
    store.insert("agistack.deliverables".into(), 4);
    assert_eq!(store.len(), 2);
    assert_eq!(store.get("agistack.agent-runtime"), Some(&1));
    assert_eq!(store.get("agistack.deliverables"), Some(&4));
    assert_eq!(store.get("agistack.bot-agent-bridge"), None);
}
