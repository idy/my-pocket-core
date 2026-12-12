//! Gizlet download protocol v1. All process and catalogue I/O runs off the UI thread.

use super::*;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::io::BufRead;
use std::process::{Child, Command, Stdio};

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(super) struct Config {
    cli: OsString,
    app: String,
    root: PathBuf,
    prefix: &'static str,
}

impl Config {
    pub(super) fn detect(root: Option<&Path>) -> Option<Self> {
        let cli = crate::shared::broker_cli()?;
        let shared = crate::shared_dir()?;
        let app = std::env::var("GIZLET_APP_ID").ok()?;
        let prefix = match app.as_str() {
            "io.gizlet.shelf" => "library",
            "io.gizlet.lingo" => "library/lingo",
            _ => return None,
        };
        let expected = shared.join(prefix);
        if root.is_some_and(|r| r != expected) {
            return None;
        }
        Some(Self { cli, app, root: expected, prefix })
    }

    fn query<T: DeserializeOwned>(&self, verb: &str) -> Option<T> {
        let out = Command::new(&self.cli).args(["download", verb, "--json"]).output().ok()?;
        out.status.success().then(|| serde_json::from_slice(&out.stdout).ok())?
    }

    pub(super) fn connect(self, events: mpsc::Sender<Event>) -> Option<Client> {
        if self.query::<Value>("capabilities")?["version"] != 1 {
            return None;
        }
        let state = Arc::new(Mutex::new(State::default()));
        let connection = Connection { config: self, events, state };
        connection.refresh();
        let reader = connection.clone();
        std::thread::spawn(move || reader.watch());
        Some(Client(connection))
    }

    fn spec<D: DeserializeOwned, E: DeserializeOwned>(&self, task: &Task, policy: Policy) -> Result<Option<Value>> {
        let (key, label, dest, mut job) = match task {
            Task::File { root, rel_dir, name, url, size, sha256 } => {
                if !plain_name(name) || !rel_dir.iter().all(|p| p.to_str().is_some_and(plain_name)) {
                    return Err(broken("invalid file destination"));
                }
                let dir = managed_path(root, rel_dir)?;
                if file_sha(&dir.join(name)).is_some_and(|s| s.eq_ignore_ascii_case(sha256)) {
                    return Ok(None);
                }
                let rel = rel_dir.join(name).to_string_lossy().replace('\\', "/");
                let dest = format!("{}/{rel}", self.prefix);
                let file = json!({"kind":"file", "url":url, "size":size, "sha256":sha256});
                (format!("file:{dest}"), name.clone(), dest, file)
            }
            Task::Episode { root, path, dir } => {
                let (container, info) = collection_info::<D, E>(root, path, policy)?;
                let ep = info.episodes.iter().find(|e| &e.dir == dir).ok_or_else(|| broken("no such episode"))?;
                if installed(&container, ep, policy) {
                    return Ok(None);
                }
                let label = if ep.title.is_empty() { dir } else { &ep.title };
                let bundle = json!({"kind":"bundle", "replace_dir":true, "stamp":stamp(ep), "files":ep.files});
                (format!("ep:{path}/{dir}"), label.clone(), format!("{}/{path}/{dir}", self.prefix), bundle)
            }
            Task::Collection { root, path } => {
                let (container, info) = collection_info::<D, E>(root, path, policy)?;
                let items: Vec<_> = info
                    .episodes
                    .iter()
                    .filter(|ep| !installed(&container, ep, policy))
                    .map(|ep| json!({"dir":ep.dir, "stamp":stamp(ep), "files":ep.files}))
                    .collect();
                if items.is_empty() {
                    return Ok(None);
                }
                let use_pack = items.len() > 1 && (!policy.pack_only_when_empty || items.len() == info.episodes.len());
                let mut archive = json!({"kind":"archive", "format":"tar.gz", "items":items});
                if let Some(pack) = info.pack.filter(|_| use_pack) {
                    archive["pack"] = json!({"url":pack.url, "size":pack.size, "sha256":pack.sha256});
                }
                let label = info.title.values().find(|s| !s.is_empty()).unwrap_or(path).clone();
                (format!("col:{path}"), label, format!("{}/{path}", self.prefix), archive)
            }
            Task::Sync { .. } => return Err(broken("sync runs in process")),
        };
        job["app_id"] = json!(self.app);
        job["scope"] = json!("shared");
        job["dedup_key"] = json!(key);
        job["dest"] = json!(dest);
        job["label"] = json!(label);
        Ok(Some(job))
    }

    fn task(&self, job: &Job) -> Option<Task> {
        if job.app_id != self.app || job.scope != "shared" {
            return None;
        }
        let root = self.root.clone();
        let rel = job.dest.strip_prefix(self.prefix)?.strip_prefix('/')?;
        let (kind, key) = job.dedup_key.split_once(':')?;
        match kind {
            "col" if key == rel => {
                inside(key)?;
                Some(Task::Collection { root, path: key.into() })
            }
            "ep" if key == rel => {
                inside(key)?;
                let (path, dir) = key.rsplit_once('/')?;
                Some(Task::Episode { root, path: path.into(), dir: dir.into() })
            }
            "file" if key == job.dest && rel.split('/').all(plain_name) => {
                let path = Path::new(rel);
                Some(Task::File {
                    root,
                    rel_dir: path.parent()?.into(),
                    name: path.file_name()?.to_str()?.into(),
                    url: String::new(),
                    size: job.total_bytes,
                    sha256: String::new(),
                })
            }
            _ => None,
        }
    }
}

fn stamp<E>(ep: &Episode<E>) -> Value {
    json!({"name":INSTALLED, "content":episode_stamp(ep)})
}

#[derive(Deserialize)]
struct Job {
    id: String,
    app_id: String,
    scope: String,
    dedup_key: String,
    dest: String,
    done_bytes: u64,
    total_bytes: u64,
    #[serde(default)]
    settled_items: u64,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Snapshot {
    revision: u64,
    finished: u64,
    settled: u64,
    active: Option<Job>,
    waiting: Vec<Job>,
    #[serde(default)]
    recent_failures: Vec<Job>,
    history: Option<Vec<Job>>,
}

// v1 retains a rolling history. Once full, its length no longer changes
// when a job finishes. Count transitions by ID so the UI still reloads.
#[derive(Default)]
struct Counters {
    jobs: HashMap<String, (bool, u64)>,
    finished: u64,
    settled: u64,
}

impl Counters {
    fn observe(&mut self, snapshot: &Snapshot) {
        let Some(history) = &snapshot.history else {
            self.finished = snapshot.finished;
            self.settled = snapshot.settled;
            return;
        };
        let mut jobs = HashMap::new();
        let live = snapshot.active.iter().chain(&snapshot.waiting).map(|j| (j, false));
        for (job, done) in history.iter().map(|j| (j, true)).chain(live) {
            let (finished, count) = self.jobs.get(&job.id).copied().unwrap_or_default();
            self.finished += u64::from(done && !finished);
            self.settled += job.settled_items.saturating_sub(count);
            jobs.insert(job.id.clone(), (done, count.max(job.settled_items)));
        }
        self.jobs = jobs;
    }
}

#[derive(Default)]
struct State {
    closed: bool,
    child: Option<Child>,
    revision: Option<u64>,
    pending: HashSet<String>,
    failures: HashSet<String>,
    counters: Counters,
}

#[derive(Clone)]
struct Connection {
    config: Config,
    events: mpsc::Sender<Event>,
    state: Arc<Mutex<State>>,
}

impl Connection {
    fn refresh(&self) {
        if let Some(snapshot) = self.config.query("list") {
            self.publish(snapshot);
        }
    }

    fn publish(&self, snapshot: Snapshot) {
        // A one-shot list after submit and the continuous watch can arrive out
        // of order. Don't roll progress back or report a failure twice.
        let mut state = self.state.lock().unwrap();
        if state.revision.is_some_and(|r| snapshot.revision <= r) {
            return;
        }
        state.counters.observe(&snapshot);
        let mut status = Status {
            current: snapshot.active.as_ref().and_then(|j| Some((self.config.task(j)?, j.done_bytes, j.total_bytes))),
            queued: snapshot.waiting.iter().filter_map(|j| self.config.task(j)).collect(),
            finished: state.counters.finished,
            settled: state.counters.settled,
            ..Default::default()
        };
        // Seed the failure history on initial attachment without replaying old
        // notifications on every app launch.
        for job in &snapshot.recent_failures {
            if state.revision.is_some() && !state.failures.contains(&job.id) {
                if let (Some(task), Some(error)) = (self.config.task(job), job.error.as_deref()) {
                    status.failures.push((task, failure(error)));
                }
            }
        }
        state.failures = snapshot.recent_failures.into_iter().map(|j| j.id).collect();
        state.pending = snapshot.waiting.into_iter().chain(snapshot.active).map(|j| j.id).collect();
        state.revision = Some(snapshot.revision);
        let _ = self.events.send(Event::Snapshot(status));
    }

    fn watch(&self) {
        loop {
            let mut state = self.state.lock().unwrap();
            if state.closed {
                return;
            }
            let child = Command::new(&self.config.cli)
                .args(["download", "watch", "--json"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            if let Ok(mut child) = child {
                let stdout = child.stdout.take().unwrap();
                state.child = Some(child);
                drop(state);
                for line in BufReader::new(stdout).lines() {
                    let Some(snapshot) = line.ok().and_then(|s| serde_json::from_str(&s).ok()) else { break };
                    self.publish(snapshot);
                }
                let mut child = self.state.lock().unwrap().child.take().unwrap();
                let _ = child.kill();
                let _ = child.wait();
            } else {
                drop(state);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

pub(super) struct Client(Connection);

impl Drop for Client {
    fn drop(&mut self) {
        // Dropping the app client stops only the observer, never a system job.
        let mut state = self.0.state.lock().unwrap();
        state.closed = true;
        if let Some(child) = &mut state.child {
            let _ = child.kill();
        }
    }
}

impl Client {
    pub(super) fn handles(&self, task: &Task) -> bool {
        match task {
            Task::Sync { .. } => false,
            Task::File { root, .. } | Task::Episode { root, .. } | Task::Collection { root, .. } => {
                root == &self.0.config.root
            }
        }
    }

    /// `false` means the content was already installed. Only a system snapshot
    /// may signal completion for a successfully submitted job.
    pub(super) fn submit<D: DeserializeOwned, E: DeserializeOwned>(&self, task: &Task, policy: Policy) -> Result<bool> {
        let config = &self.0.config;
        let Some(spec) = config.spec::<D, E>(task, policy)? else { return Ok(false) };
        let mut child = Command::new(&config.cli)
            .args(["download", "submit", "-", "--json"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(broken)?;
        let write = serde_json::to_writer(child.stdin.take().unwrap(), &spec);
        let out = child.wait_with_output().map_err(broken)?;
        if !out.status.success() {
            return Err(failure(String::from_utf8_lossy(&out.stderr).trim()));
        }
        write.map_err(broken)?;
        let reply: Value = serde_json::from_slice(&out.stdout).map_err(broken)?;
        let id =
            reply["job_id"].as_str().filter(|id| !id.is_empty()).ok_or_else(|| broken("missing download job id"))?;
        if !self.0.state.lock().unwrap().pending.contains(id) {
            self.0.refresh();
        }
        Ok(true)
    }
}

fn failure(error: &str) -> Failure {
    if let Some(n) = error.strip_prefix("no_space(").and_then(|s| s.strip_suffix(')')).and_then(|s| s.parse().ok()) {
        Failure::NoSpace(n)
    } else if let Some(message) = error.strip_prefix("network:") {
        Failure::Network(message.trim().into())
    } else {
        broken(error)
    }
}
