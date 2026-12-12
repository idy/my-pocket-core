use super::*;

fn config(base: &Path) -> Config {
    Config {
        cli: base.join("gizlet").into_os_string(),
        app: "io.gizlet.lingo".into(),
        root: base.join("library/lingo"),
        prefix: "library/lingo",
    }
}

fn job(id: &str) -> Value {
    json!({"id":id,"app_id":"io.gizlet.lingo","scope":"shared","dedup_key":"col:en/book",
        "dest":"library/lingo/en/book","done_bytes":20,"total_bytes":80,"settled_items":1})
}

#[test]
fn snapshot_revisions_drain_failures_and_count_rolling_history() {
    let (events, rx) = mpsc::channel();
    let conn = Connection { config: config(Path::new("shared")), events, state: Default::default() };
    let mut failed = job("old");
    failed["error"] = json!("network: reboot");
    let mut snap = json!({"revision":1,"finished":1,"settled":2,"active":job("current"),"waiting":[],
        "history":[failed],"recent_failures":[failed]});
    let read = |s: &Value| {
        conn.publish(serde_json::from_value(s.clone()).unwrap());
        let Event::Snapshot(status) = rx.try_recv().unwrap() else { panic!() };
        status
    };
    let s = read(&snap);
    assert_eq!(s.whole("en/book"), Some(Some(0.25)));
    assert_eq!((s.finished, s.settled), (1, 2));
    assert!(s.failures.is_empty());
    failed["id"] = json!("current");
    failed["error"] = json!("no_space(902)");
    snap["revision"] = json!(2);
    snap["active"] = Value::Null;
    snap["recent_failures"] = json!([failed]);
    snap["history"] = json!([failed]);
    let s = read(&snap);
    assert_eq!((s.finished, s.settled), (2, 2));
    assert_eq!(s.failures[0].1, Failure::NoSpace(902));
    snap["revision"] = json!(3);
    assert!(read(&snap).failures.is_empty());
    snap["revision"] = json!(2);
    conn.publish(serde_json::from_value(snap).unwrap());
    assert!(rx.try_recv().is_err());
    assert_eq!(failure("network: offline"), Failure::Network("offline".into()));
}

#[cfg(unix)]
mod cli {
    use super::*;
    use crate::catalog::tests::{temp, MPV_POLICY};
    use std::os::unix::fs::PermissionsExt;

    fn mock(base: &Path, script: &str) -> Config {
        let c = config(base);
        fs::create_dir_all(&c.root).unwrap();
        fs::write(&c.cli, format!("#!/bin/sh\nset -eu\ncd \"${{0%/*}}\"\n{script}\n")).unwrap();
        fs::set_permissions(&c.cli, fs::Permissions::from_mode(0o700)).unwrap();
        c
    }

    fn wait(dl: &Downloads, done: impl Fn(&Status) -> bool) -> Status {
        for _ in 0..500 {
            let s = dl.status();
            if done(&s) {
                return s;
            }
            assert!(s.failures.is_empty(), "{:?}", s.failures);
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("timeout: {:?}", dl.status());
    }

    fn file(root: &Path, source: &Path) -> Task {
        Task::File {
            root: root.into(),
            rel_dir: ".book-covers".into(),
            name: "a.jpg".into(),
            url: format!("file://{}", source.display()),
            size: 3,
            sha256: file_sha(source).unwrap(),
        }
    }

    #[test]
    fn submits_jobs_via_stdin_without_falling_back_after_a_lost_reply() {
        let base = temp("service");
        let c = mock(
            &base,
            r#"
case "$*" in
 'download capabilities --json') printf '{"version":1}' ;;
 'download list --json') printf '{"revision":1,"finished":0,"settled":0,"waiting":[]}' ;;
 'download watch --json') exit 1 ;;
 'download submit - --json')
   cat > request.tmp
   if [ -f archive ]; then
     if [ -f bundle ]; then mv request.tmp file; exit 1; fi
     mv request.tmp bundle
   else mv request.tmp archive; fi
   printf '{"job_id":"dl-12"}' ;;
 *) exit 2 ;;
esac"#,
        );
        let src = base.join("cover");
        fs::write(&src, b"img").unwrap();
        let root = c.root.clone();
        let dir = root.join("en/book");
        fs::create_dir_all(&dir).unwrap();
        let files = vec![RemoteFile {
            name: "a.jpg".into(),
            url: "https://example.org/a.jpg".into(),
            size: 3,
            sha256: file_sha(&src).unwrap(),
        }];
        let episodes: Vec<Episode> = ["a", "b", "c"]
            .into_iter()
            .map(|s| Episode { dir: s.into(), files: files.clone(), ..Default::default() })
            .collect();
        let pack = json!({"url":"https://example.org/book","sha256":"1".repeat(64),"size":50});
        fs::write(dir.join(DESCRIPTOR), json!({"episodes":episodes,"pack":pack}).to_string()).unwrap();
        let collection = Task::Collection { root: root.clone(), path: "en/book".into() };
        let dl = Downloads::worker::<Empty, Empty>(MPV_POLICY, Some(c.clone()));
        dl.push(collection.clone());
        dl.push(Task::Episode { root: root.clone(), path: "en/book".into(), dir: "a".into() });
        dl.push(file(&root, &src));
        let status = wait(&dl, |s| !s.failures.is_empty());
        assert_eq!(status.finished, 1);
        assert!(dl.status().failures.is_empty());
        assert!(!root.join(".book-covers/a.jpg").exists());
        let load = |name: &str| serde_json::from_slice::<Value>(&fs::read(base.join(name)).unwrap()).unwrap();
        let archive = load("archive");
        assert_eq!(archive["dedup_key"], "col:en/book");
        assert_eq!(archive["pack"], pack);
        assert_eq!(archive["items"][0]["stamp"]["content"], episode_stamp(&episodes[0]));
        let bundle = load("bundle");
        assert_eq!(bundle["dest"], "library/lingo/en/book/a");
        assert_eq!(bundle["dedup_key"], "ep:en/book/a");
        assert_eq!(bundle["stamp"]["name"], INSTALLED);
        assert_eq!(load("file")["dedup_key"], "file:library/lingo/.book-covers/a.jpg");
        fs::create_dir(dir.join("a")).unwrap();
        fs::copy(&src, dir.join("a/a.jpg")).unwrap();
        let partial = c.spec::<Empty, Empty>(&collection, MPV_POLICY).unwrap().unwrap();
        assert!(partial.get("pack").is_none());
        assert_eq!(partial["items"].as_array().unwrap().len(), 2);
        dl.push(file(&base.join("private"), &src));
        wait(&dl, |s| s.finished == 2);
        assert_eq!(fs::read(base.join("private/.book-covers/a.jpg")).unwrap(), b"img");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn reattaches_and_reconnects_watch() {
        let base = temp("watch");
        let c = mock(
            &base,
            r#"
case "$*" in
 'download capabilities --json') printf '{"version":1}' ;;
 'download list --json') cat initial ;;
 'download watch --json')
   if [ ! -f seen ]; then touch seen; exit 1; fi
   printf '{"revision":3,"finished":1,"settled":4,"active":null,"waiting":[]}\n' ;;
 *) exit 2 ;;
esac"#,
        );
        fs::write(
            base.join("initial"),
            json!({"revision":1,"finished":0,"settled":1,"active":job("dl-1"),"waiting":[]}).to_string(),
        )
        .unwrap();
        let dl = Downloads::worker::<Empty, Empty>(MPV_POLICY, Some(c));
        wait(&dl, |s| s.whole("en/book") == Some(Some(0.25)));
        let status = wait(&dl, |s| s.finished == 1);
        assert!(status.current.is_none() && status.settled == 4);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn old_cli_uses_local_worker() {
        let base = temp("old-cli");
        let c = mock(&base, "exit 2");
        let src = base.join("cover");
        fs::write(&src, b"img").unwrap();
        let task = file(&c.root, &src);
        let dl = Downloads::worker::<Empty, Empty>(MPV_POLICY, Some(c.clone()));
        dl.push(task);
        wait(&dl, |s| s.finished == 1);
        assert_eq!(fs::read(c.root.join(".book-covers/a.jpg")).unwrap(), b"img");
        fs::remove_dir_all(base).unwrap();
    }
}
