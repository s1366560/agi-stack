use super::*;

fn workspace() -> PathBuf {
    let root = std::env::temp_dir().join(format!("skill-write-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn write(root: &Path, raw: &str, version: Option<&str>) -> Result<String, WriteError> {
    let view = SkillCatalog::discover(root, None);
    save(root, &view, "review", raw, version)
}

const FIRST: &str = "---\nname: review\ndescription: Test\n---\nfirst";
const SECOND: &str = "---\nname: review\ndescription: Test\n---\nsecond";

#[test]
fn concurrent_creates_and_edits_have_one_winner_and_clean_up_temporary_files() {
    let root = workspace();
    let dir = root.join(".agents/skills/review");
    let target = dir.join("SKILL.md");
    let mut version = None;
    for pair in [
        [FIRST.to_owned(), SECOND.to_owned()],
        [format!("{FIRST}!"), format!("{SECOND}!")],
    ] {
        // Simulate clients that both read the very same snapshot before committing.
        let view = SkillCatalog::discover(&root, None);
        let barrier = std::sync::Barrier::new(2);
        let race = |raw: &str| {
            barrier.wait();
            save(&root, &view, "review", raw, version.as_deref())
        };
        let results = std::thread::scope(|s| {
            let a = s.spawn(|| race(&pair[0]));
            let b = s.spawn(|| race(&pair[1]));
            [a.join().unwrap(), b.join().unwrap()]
        });
        let winner = results.iter().position(Result::is_ok).unwrap();
        assert_eq!(results[1 - winner].as_ref().unwrap_err().0, 409);
        assert_eq!(fs::read_to_string(&target).unwrap(), pair[winner]);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        version = Some(results[winner].as_ref().unwrap().clone());
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn interrupted_stage_keeps_existing_file_and_version_does_not_cross_workspaces() {
    let first = workspace();
    let second = workspace();
    let version = write(&first, FIRST, None).unwrap();
    write(&second, FIRST, None).unwrap();
    let dir = second.join(".agents/skills/review");
    let staged = StagedFile::write(&dir, SECOND).unwrap();
    drop(staged);
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    assert_eq!(write(&second, SECOND, Some(&version)).unwrap_err().0, 409);
    assert_eq!(fs::read_to_string(dir.join("SKILL.md")).unwrap(), FIRST);
    fs::remove_dir_all(first).unwrap();
    fs::remove_dir_all(second).unwrap();
}

#[test]
fn corrupt_files_are_not_replaced_even_when_absent_from_the_index() {
    let root = workspace();
    let dir = root.join(".agents/skills/review");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), [0xff]).unwrap();
    assert_eq!(write(&root, FIRST, None).unwrap_err().0, 409);
    assert_eq!(fs::read(dir.join("SKILL.md")).unwrap(), [0xff]);
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn a_symlinked_agents_directory_is_rejected_before_creating_any_directories() {
    let root = workspace();
    let other = workspace();
    std::os::unix::fs::symlink(&other, root.join(".agents")).unwrap();
    assert_eq!(write(&root, FIRST, None).unwrap_err().0, 403);
    assert!(!other.join("skills").exists());
    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(other).unwrap();
}

#[cfg(unix)]
#[test]
fn staged_files_are_private_and_edits_preserve_access_modes() {
    use std::os::unix::fs::PermissionsExt;

    let root = workspace();
    let staged = StagedFile::write(&root, FIRST).unwrap();
    assert_eq!(
        staged.0.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    drop(staged);
    let file = root.join(".agents/skills/review/SKILL.md");
    let version = write(&root, FIRST, None).unwrap();
    for mode in [0o600, 0o640] {
        fs::set_permissions(&file, fs::Permissions::from_mode(mode)).unwrap();
        write(&root, FIRST, Some(&version)).unwrap();
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, mode);
    }
    fs::remove_dir_all(root).unwrap();
}
