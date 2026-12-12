use super::*;

fn base(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("my-pocket-migration-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

fn library(root: &Path, project: &str) {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join(SYNCED), serde_json::json!({"url": default_catalog_url(project)}).to_string()).unwrap();
}

fn install(root: &Path, name: &str, stamp: &str) {
    let ep = root.join(name);
    fs::create_dir_all(&ep).unwrap();
    fs::write(ep.join(INSTALLED), stamp).unwrap();
    fs::write(ep.join("audio"), stamp).unwrap();
}

#[test]
fn only_official_content_moves_and_only_the_requested_subtree() {
    let base = base("source");
    let save = base.join("save");
    let shared = base.join("shared");
    let old = save.join("library/lingo");
    let run = || migrate(&save, &shared, Some("lingo"), None).unwrap();
    install(&old, "book/unit", "first");
    fs::write(save.join("history.jsonl"), "private").unwrap();
    fs::write(save.join("library/private"), "private").unwrap();
    run();
    for sync in ["{", r#"{"url":"https://custom.example/pocket-dir.json"}"#] {
        fs::write(old.join(SYNCED), sync).unwrap();
        run();
    }
    library(&old, "my-pocket-library");
    run();
    assert!(old.exists() && !shared.exists());
    library(&old, "my-pocket-vocabulary");
    run();
    run();
    assert!(!old.exists());
    assert!(save.join("history.jsonl").is_file() && save.join("library/private").is_file());
    assert!(shared.join("library/lingo/book/unit/audio").is_file());
    assert!(migrate(&save, &shared, Some("../escape"), None).is_err());
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn merge_keeps_conflicts_and_recovers_on_retry() {
    let base = base("merge");
    let save = base.join("save");
    let shared = base.join("shared");
    let (old, new) = (save.join("library"), shared.join("library"));
    for root in [&old, &new] {
        library(root, "my-pocket-library");
        install(root, "album/identical", "same");
        install(root, "album/damaged", "same");
    }
    fs::write(new.join("album/damaged/audio"), "oops").unwrap();
    install(&old, "album/missing", "old");
    install(&old, "album/conflict", "old");
    install(&new, "album/conflict", "new");
    let run = || migrate(&save, &shared, None, None).unwrap();
    run();
    run();
    assert!(new.join("album/missing").join(INSTALLED).is_file());
    assert!(!old.join("album/identical").exists());
    assert_eq!(fs::read(old.join("album/conflict/audio")).unwrap(), b"old");
    assert_eq!(fs::read(new.join("album/conflict/audio")).unwrap(), b"new");
    assert_eq!(fs::read(old.join("album/damaged/audio")).unwrap(), b"same");
    fs::remove_dir_all(new.join("album/conflict")).unwrap();
    fs::remove_dir_all(new.join("album/damaged")).unwrap();
    run();
    assert!(!old.exists());
    assert!(new.join("album/damaged/audio").is_file());
    fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn migration_refuses_symlinks_without_losing_provenance() {
    let base = base("links");
    let (save, shared) = (base.join("save"), base.join("shared"));
    let old = save.join("library");
    library(&old, "my-pocket-library");
    install(&old, "book/unit", "first");
    library(&shared.join("library"), "my-pocket-library");
    let link = shared.join("library/book");
    std::os::unix::fs::symlink(base.canonicalize().unwrap(), &link).unwrap();
    assert!(migrate(&save, &shared, None, None).is_err());
    assert!(old.join(SYNCED).exists() && !base.join("unit").exists());
    fs::remove_file(link).unwrap();
    migrate(&save, &shared, None, None).unwrap();
    assert!(shared.join("library/book/unit/audio").exists());
    fs::remove_dir_all(base).unwrap();
}

#[cfg(unix)]
#[test]
fn broker_recovers_staged_import_even_when_save_is_gone() {
    use std::os::unix::fs::PermissionsExt;
    let base = base("broker");
    let (save, shared, cli) = (base.join("save"), base.join("shared"), base.join("gizlet"));
    let import = shared.join(".gizlet-import/p1/library/lingo");
    let dest = shared.join("library/lingo");
    library(&import, "my-pocket-vocabulary");
    library(&dest, "my-pocket-vocabulary");
    install(&import, "book/unit", "old");
    let run = |reply: &str| {
        fs::write(
            &cli,
            format!("#!/bin/sh\n[ \"$*\" = 'shared migrate library/lingo --json' ] || exit 2\nprintf '%s' '{reply}'\n"),
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        migrate(&save, &shared, Some("lingo"), Some(cli.as_os_str()))
    };
    assert!(run(r#"{"import":".gizlet-import/../library/lingo"}"#).is_err());
    assert!(import.exists());
    run(r#"{"import":".gizlet-import/p1/library/lingo"}"#).unwrap();
    run(r#"{"import":null}"#).unwrap();
    assert!(dest.join("book/unit/audio").exists() && !import.exists());
    fs::remove_dir_all(base).unwrap();
}
