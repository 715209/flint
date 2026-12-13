use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::clipboard;
use crate::providers::Notify;

use super::icon_cache::IconCache;
use super::manifest::Manifest;

const RESTART_INTERVAL: Duration = Duration::from_secs(5);
const ACTIVATE_TIMEOUT: Duration = Duration::from_millis(150);

/// Which of an item's actions to run.
#[derive(Debug, Clone, Copy)]
pub enum Activation<'a> {
    /// The item's `action`.
    Action,
    /// The item's `alt_action`.
    AltAction,
    /// One of the item's `actions`, by id.
    Listed(&'a str),
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProcessAction {
    pub id: String,
    pub label: String,
    /// `"shift+enter"` or `"delete"`.
    pub shortcut: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProcessItem {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
    pub kind: Option<String>,
    pub action: Option<String>,
    pub icon: Option<String>,
    pub preview: Option<String>,
    pub alt_action: Option<String>,
    /// Replaces `action`/`alt_action` when not empty.
    #[serde(default)]
    pub actions: Vec<ProcessAction>,
    pub score: Option<f32>,
    #[serde(default)]
    pub confirm: bool,
    /// What stepping into the item lists. Keys are unique across the whole reply.
    #[serde(default)]
    pub children: Vec<ProcessItem>,
}

/// Something a text action can be aimed at.
#[derive(Debug, Clone, Deserialize)]
pub struct ProcessTarget {
    pub key: String,
    pub title: String,
    #[serde(default)]
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct Snapshot {
    pub id: u64,
    pub mode: bool,
    pub items: Vec<ProcessItem>,
}

#[derive(Default)]
struct State {
    generation: u64,
    latest_id: u64,
    latest_mode: bool,
    changed_generation: u64,
    snapshot: Option<Snapshot>,
    done_count: u64,
    done: Done,
    /// The answer to the `text_targets` request with this id.
    targets: Option<(u64, Vec<ProcessTarget>)>,
}

type SharedState = Arc<(Mutex<State>, Condvar)>;

pub struct Host {
    name: &'static str,
    command: Vec<String>,
    directory: PathBuf,
    bundled_dir: Option<PathBuf>,
    settings: Value,
    notify: Notify,
    icons: IconCache,
    state: SharedState,
    next_id: u64,
    last_spawn: Option<Instant>,
    running: Option<RunningProcess>,
}

struct RunningProcess {
    child: Option<Child>,
    pid: u32,
    alive: Arc<AtomicBool>,
    sender: mpsc::Sender<Value>,
}

struct SpawnContext {
    name: &'static str,
    settings: Value,
    bundled_dir: Option<PathBuf>,
    generation: u64,
    state: SharedState,
    notify: Notify,
    icons: IconCache,
}

impl Drop for RunningProcess {
    fn drop(&mut self) {
        let Some(child) = self.child.take() else {
            return;
        };
        let pid = self.pid as i32;
        unsafe {
            libc::kill(-pid, libc::SIGTERM);
        }
        let alive = self.alive.clone();
        let worker_alive = alive.clone();
        let deadline = Instant::now() + Duration::from_millis(500);
        let (child_sender, child_receiver) = mpsc::sync_channel(1);
        let stop_thread = std::thread::Builder::new()
            .name("flint-extension-stop".into())
            .spawn(move || {
                if let Ok(child) = child_receiver.recv() {
                    stop_child(child, pid, worker_alive, deadline);
                }
            });
        match stop_thread {
            Ok(_) => {
                if let Err(error) = child_sender.send(child) {
                    stop_child(error.0, pid, alive, deadline);
                }
            }
            Err(error) => {
                eprintln!("flint: cannot start extension stop thread for pid {pid}: {error}");
                stop_child(child, pid, alive, deadline);
            }
        }
    }
}

fn stop_child(mut child: Child, pid: i32, alive: Arc<AtomicBool>, deadline: Instant) {
    loop {
        let child_exited = match child.try_wait() {
            Ok(Some(_)) => true,
            Ok(None) => false,
            Err(error) => {
                eprintln!("flint: cannot check extension process {pid} while stopping: {error}");
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                break;
            }
        };
        if child_exited && !alive.load(Ordering::Acquire) {
            break;
        }
        if Instant::now() >= deadline {
            if !child_exited || alive.load(Ordering::Acquire) {
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if let Err(error) = child.wait() {
        eprintln!("flint: cannot reap extension process {pid}: {error}");
    }
}

#[derive(Deserialize)]
struct Results {
    id: u64,
    items: Vec<ProcessItem>,
}

#[derive(Deserialize)]
struct Targets {
    id: u64,
    items: Vec<ProcessTarget>,
}

/// How an extension answered an activation.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Done {
    /// `"hide"` when missing.
    #[serde(default)]
    pub effect: Option<String>,
    /// The text for the `"query"` effect.
    #[serde(default)]
    pub query: Option<String>,
    /// The application whose window the `"focus"` effect brings forward.
    #[serde(default)]
    pub app: Option<String>,
}

#[derive(Deserialize)]
struct CopyText {
    text: String,
    #[serde(default)]
    sensitive: bool,
}

#[derive(Deserialize)]
struct CopyFile {
    path: PathBuf,
    mime: String,
}

const MAX_IMAGE_COPY_BYTES: u64 = 20 * 1024 * 1024;

impl Host {
    pub fn new(
        manifest: &Manifest,
        notify: Notify,
        icons: IconCache,
        bundled_dir: Option<PathBuf>,
    ) -> Option<Self> {
        let command = manifest.exec.clone()?;
        let mut host = Self {
            name: manifest.name,
            command,
            directory: manifest.path.clone(),
            bundled_dir,
            settings: manifest.settings.clone(),
            notify,
            icons,
            state: Arc::new((Mutex::new(State::default()), Condvar::new())),
            next_id: 0,
            last_spawn: None,
            running: None,
        };
        host.ensure_running();
        Some(host)
    }

    pub fn query(&mut self, query: &str, mode: bool) {
        self.ensure_running();
        self.next_id += 1;
        let id = self.next_id;
        {
            let mut state = self.state.0.lock().expect("extension state lock poisoned");
            state.latest_id = id;
            state.latest_mode = mode;
        }
        self.send(json!({
            "type": "query",
            "id": id,
            "query": query,
            "mode": mode,
        }));
    }

    pub fn shown(&mut self) {
        self.next_id += 1;
        {
            let mut state = self.state.0.lock().expect("extension state lock poisoned");
            state.latest_id = self.next_id;
            state.snapshot = None;
        }
        self.ensure_running();
        self.send(json!({"type": "shown"}));
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        self.state
            .0
            .lock()
            .expect("extension state lock poisoned")
            .snapshot
            .clone()
    }

    pub fn latest_id(&self) -> u64 {
        self.state
            .0
            .lock()
            .expect("extension state lock poisoned")
            .latest_id
    }

    pub fn changed_generation(&self) -> u64 {
        self.state
            .0
            .lock()
            .expect("extension state lock poisoned")
            .changed_generation
    }

    pub fn activate(&mut self, key: &str, activation: Activation<'_>) -> Option<Done> {
        self.request_done(match activation {
            Activation::Action => json!({"type": "activate", "key": key}),
            Activation::AltAction => json!({"type": "activate", "key": key, "alt": true}),
            Activation::Listed(id) => json!({"type": "activate", "key": key, "action": id}),
        })
    }

    /// Runs one of the manifest's text actions on `text`.
    pub fn text_action(&mut self, action: &str, text: &str, target: Option<&str>) -> Option<Done> {
        self.ensure_running();
        let mut message = json!({"type": "text_action", "action": action, "text": text});
        if let Some(target) = target {
            message["target"] = target.into();
        }
        self.request_done(message)
    }

    /// What a text action can be aimed at, or `None` when the extension did not answer
    /// in time.
    pub fn text_targets(&mut self, action: &str, text: &str) -> Option<Vec<ProcessTarget>> {
        self.ensure_running();
        let sender = self.running.as_ref()?.sender.clone();
        self.next_id += 1;
        let id = self.next_id;
        let state = self.state.0.lock().expect("extension state lock poisoned");
        let message = json!({"type": "text_targets", "id": id, "action": action, "text": text});
        if sender.send(message).is_err() {
            return None;
        }
        let answered = |state: &State| state.targets.as_ref().is_some_and(|(at, _)| *at == id);
        let (mut state, _) = self
            .state
            .1
            .wait_timeout_while(state, ACTIVATE_TIMEOUT, |state| !answered(state))
            .expect("extension state lock poisoned while waiting for targets");
        answered(&state)
            .then(|| state.targets.take())
            .flatten()
            .map(|(_, items)| items)
    }

    fn request_done(&mut self, message: Value) -> Option<Done> {
        let sender = self.running.as_ref()?.sender.clone();
        let state = self.state.0.lock().expect("extension state lock poisoned");
        let done_count = state.done_count;
        if sender.send(message).is_err() {
            return None;
        }
        let (state, _) = self
            .state
            .1
            .wait_timeout_while(state, ACTIVATE_TIMEOUT, |state| {
                state.done_count == done_count
            })
            .expect("extension state lock poisoned while waiting for activation");
        (state.done_count != done_count).then(|| state.done.clone())
    }

    fn send(&self, message: Value) {
        if let Some(process) = &self.running
            && let Err(error) = process.sender.send(message)
        {
            eprintln!("flint: cannot send to extension {}: {error}", self.name);
        }
    }

    fn ensure_running(&mut self) {
        let running = self.running.as_mut().is_some_and(|process| {
            process
                .child
                .as_mut()
                .is_some_and(|child| match child.try_wait() {
                    Ok(None) => process.alive.load(Ordering::Acquire),
                    Ok(Some(_)) => false,
                    Err(error) => {
                        eprintln!("flint: cannot check extension {}: {error}", self.name);
                        false
                    }
                })
        });
        if running {
            return;
        }
        if self.running.take().is_some() {
            self.next_generation();
        }
        if self
            .last_spawn
            .is_some_and(|last| last.elapsed() < RESTART_INTERVAL)
        {
            return;
        }
        self.last_spawn = Some(Instant::now());
        let generation = self.next_generation();
        match spawn(
            &self.command,
            &self.directory,
            SpawnContext {
                name: self.name,
                settings: self.settings.clone(),
                bundled_dir: self.bundled_dir.clone(),
                generation,
                state: self.state.clone(),
                notify: self.notify.clone(),
                icons: self.icons.clone(),
            },
        ) {
            Ok(process) => self.running = Some(process),
            Err(error) => eprintln!("flint: cannot start extension {}: {error}", self.name),
        }
    }

    fn next_generation(&self) -> u64 {
        let mut state = self.state.0.lock().expect("extension state lock poisoned");
        state.generation = state.generation.wrapping_add(1);
        state.generation
    }
}

fn spawn(
    argv: &[String],
    directory: &Path,
    context: SpawnContext,
) -> std::io::Result<RunningProcess> {
    let SpawnContext {
        name,
        settings,
        bundled_dir,
        generation,
        state,
        notify,
        icons,
    } = context;
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let executable =
        resolve_executable(&argv[0], directory, exe_dir.as_deref(), is_executable_file);
    let mut command = Command::new(executable);
    command
        .args(&argv[1..])
        .current_dir(directory)
        .env("FLINT_EXTENSION", name)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .process_group(0);
    unsafe {
        command.pre_exec(|| {
            #[cfg(target_os = "linux")]
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM as libc::c_ulong) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    if let Some(path) = python_path(bundled_dir.as_deref()) {
        command.env("PYTHONPATH", path);
    }
    let mut child = command.spawn()?;
    let pid = child.id();
    let stdin = child.stdin.take().expect("extension stdin was not piped");
    let stdout = child.stdout.take().expect("extension stdout was not piped");
    let alive = Arc::new(AtomicBool::new(true));
    let (sender, receiver) = mpsc::channel::<Value>();
    sender
        .send(json!({
            "type": "init",
            "protocol": 1,
            "settings": settings,
        }))
        .expect("extension writer thread has not started");
    let writer_name = name;
    std::thread::Builder::new()
        .name(format!("flint-ext-write-{name}"))
        .spawn(move || writer_loop(stdin, receiver, writer_name))?;

    let reader_alive = alive.clone();
    std::thread::Builder::new()
        .name(format!("flint-ext-read-{name}"))
        .spawn(move || reader_loop(stdout, name, generation, state, notify, icons, reader_alive))?;
    Ok(RunningProcess {
        child: Some(child),
        pid,
        alive,
        sender,
    })
}

fn resolve_executable(
    program: &str,
    extension_dir: &Path,
    exe_dir: Option<&Path>,
    is_executable: impl FnOnce(&Path) -> bool,
) -> PathBuf {
    let program_path = Path::new(program);
    if program.contains('/') {
        if program_path.is_absolute() {
            program_path.to_path_buf()
        } else {
            extension_dir.join(program_path)
        }
    } else if let Some(exe_dir) = exe_dir {
        let candidate = exe_dir.join(program);
        if is_executable(&candidate) {
            candidate
        } else {
            program_path.to_path_buf()
        }
    } else {
        program_path.to_path_buf()
    }
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn writer_loop(mut stdin: impl Write, receiver: mpsc::Receiver<Value>, name: &'static str) {
    for message in receiver {
        if let Err(error) = serde_json::to_writer(&mut stdin, &message) {
            eprintln!("flint: cannot write to extension {name}: {error}");
            break;
        }
        if let Err(error) = stdin.write_all(b"\n").and_then(|()| stdin.flush()) {
            eprintln!("flint: cannot write to extension {name}: {error}");
            break;
        }
    }
}

fn reader_loop(
    stdout: impl std::io::Read,
    name: &'static str,
    generation: u64,
    state: SharedState,
    notify: Notify,
    icons: IconCache,
    alive: Arc<AtomicBool>,
) {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => handle_line(&line, name, generation, &state, &notify, &icons),
            Err(error) => {
                eprintln!("flint: cannot read from extension {name}: {error}");
                break;
            }
        }
    }
    alive.store(false, Ordering::Release);
}

fn handle_line(
    line: &str,
    name: &'static str,
    generation: u64,
    state: &SharedState,
    notify: &Notify,
    icons: &IconCache,
) {
    if state
        .0
        .lock()
        .expect("extension state lock poisoned")
        .generation
        != generation
    {
        return;
    }
    let message: Value = match serde_json::from_str(line) {
        Ok(message) => message,
        Err(error) => {
            eprintln!("flint: malformed message from extension {name}: {error}");
            return;
        }
    };
    let kind = match message.get("type").and_then(Value::as_str) {
        Some(kind) => kind.to_owned(),
        None => {
            eprintln!("flint: message from extension {name} has no string type");
            return;
        }
    };
    match kind.as_str() {
        "results" => {
            let results: Results = match serde_json::from_value(message) {
                Ok(results) => results,
                Err(error) => {
                    eprintln!("flint: malformed results from extension {name}: {error}");
                    return;
                }
            };
            let current = state.0.lock().expect("extension state lock poisoned");
            if current.generation != generation || current.latest_id != results.id {
                return;
            }
            drop(current);
            for item in &results.items {
                icons.resolve(item.icon.as_deref());
            }
            if accept_results(state, generation, results.id, results.items) {
                notify.changed();
            }
        }
        "done" => {
            let done: Done = match serde_json::from_value(message) {
                Ok(done) => done,
                Err(error) => {
                    eprintln!(
                        "flint: malformed activation response from extension {name}: {error}"
                    );
                    return;
                }
            };
            let mut current = state.0.lock().expect("extension state lock poisoned");
            if current.generation != generation {
                return;
            }
            current.done = done;
            current.done_count += 1;
            state.1.notify_all();
        }
        "targets" => {
            let targets: Targets = match serde_json::from_value(message) {
                Ok(targets) => targets,
                Err(error) => {
                    eprintln!("flint: malformed targets from extension {name}: {error}");
                    return;
                }
            };
            let mut current = state.0.lock().expect("extension state lock poisoned");
            if current.generation != generation {
                return;
            }
            current.targets = Some((targets.id, targets.items));
            state.1.notify_all();
        }
        "changed" => {
            let mut current = state.0.lock().expect("extension state lock poisoned");
            if current.generation != generation {
                return;
            }
            current.changed_generation += 1;
            drop(current);
            notify.changed();
        }
        "copy" => {
            if message.get("path").is_some() {
                let copy: CopyFile = match serde_json::from_value(message) {
                    Ok(copy) => copy,
                    Err(error) => {
                        eprintln!(
                            "flint: malformed file copy message from extension {name}: {error}"
                        );
                        return;
                    }
                };
                copy_image_file(copy);
                return;
            }
            let copy: CopyText = match serde_json::from_value(message) {
                Ok(copy) => copy,
                Err(error) => {
                    eprintln!("flint: malformed copy message from extension {name}: {error}");
                    return;
                }
            };
            clipboard::copy_text(copy.text, copy.sensitive);
        }
        "type" => match message.get("text").and_then(Value::as_str) {
            Some(text) => crate::typing::type_text(text.to_owned()),
            None => eprintln!("flint: malformed type message from extension {name}"),
        },
        _ => {}
    }
}

fn valid_image_copy(path: &Path, mime: &str, size: u64) -> bool {
    path.is_absolute()
        && mime.strip_prefix("image/").is_some_and(|subtype| {
            !subtype.is_empty()
                && subtype
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
        })
        && size <= MAX_IMAGE_COPY_BYTES
}

fn copy_image_file(copy: CopyFile) {
    if !copy.path.is_absolute() {
        return;
    }
    let mut file = match std::fs::File::open(&copy.path) {
        Ok(file) => file,
        Err(error) => {
            eprintln!(
                "flint: cannot read extension copy file {}: {error}",
                copy.path.display()
            );
            return;
        }
    };
    let size = match file.metadata() {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            eprintln!(
                "flint: cannot inspect extension copy file {}: {error}",
                copy.path.display()
            );
            return;
        }
    };
    if !valid_image_copy(&copy.path, &copy.mime, size) {
        return;
    }
    let mut data = Vec::with_capacity(size as usize);
    if Read::by_ref(&mut file)
        .take(MAX_IMAGE_COPY_BYTES + 1)
        .read_to_end(&mut data)
        .is_err()
        || data.len() as u64 > MAX_IMAGE_COPY_BYTES
    {
        return;
    }
    clipboard::copy(data, &copy.mime, false);
}

fn accept_results(state: &SharedState, generation: u64, id: u64, items: Vec<ProcessItem>) -> bool {
    let mut current = state.0.lock().expect("extension state lock poisoned");
    if current.generation != generation || current.latest_id != id {
        return false;
    }
    current.snapshot = Some(Snapshot {
        id,
        mode: current.latest_mode,
        items,
    });
    true
}

fn python_path(bundled_dir: Option<&Path>) -> Option<std::ffi::OsString> {
    let mut paths = vec![bundled_dir?.join("lib")];
    if let Some(current) = std::env::var_os("PYTHONPATH") {
        paths.extend(std::env::split_paths(&current));
    }
    std::env::join_paths(paths).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(key: &str) -> ProcessItem {
        ProcessItem {
            key: key.into(),
            title: key.into(),
            detail: String::new(),
            kind: None,
            action: None,
            icon: None,
            preview: None,
            alt_action: None,
            actions: Vec::new(),
            score: None,
            confirm: false,
            children: Vec::new(),
        }
    }

    #[test]
    fn children_are_optional_and_nest() {
        let plain: ProcessItem = serde_json::from_str(r#"{"key":"a","title":"A"}"#).unwrap();
        assert!(plain.children.is_empty());
        let nested: ProcessItem = serde_json::from_str(
            r#"{"key":"a","title":"A","children":[
                {"key":"a/b","title":"B","children":[{"key":"a/b/c","title":"C"}]}
            ]}"#,
        )
        .unwrap();
        assert_eq!(nested.children[0].children[0].key, "a/b/c");
    }

    #[test]
    fn drops_stale_result_ids() {
        let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
        {
            let mut current = state.0.lock().unwrap();
            current.generation = 2;
            current.latest_id = 2;
            current.latest_mode = true;
        }

        assert!(!accept_results(
            &state,
            1,
            2,
            vec![item("stale generation")]
        ));
        assert!(!accept_results(&state, 2, 1, vec![item("stale id")]));
        assert!(state.0.lock().unwrap().snapshot.is_none());
        assert!(accept_results(&state, 2, 2, vec![item("current")]));
        let snapshot = state.0.lock().unwrap().snapshot.clone().unwrap();
        assert_eq!(snapshot.items[0].key, "current");
        assert!(snapshot.mode);

        {
            let mut current = state.0.lock().unwrap();
            current.latest_id = 3;
            current.latest_mode = false;
        }
        assert!(accept_results(&state, 2, 3, vec![item("main")]));
        assert!(!state.0.lock().unwrap().snapshot.as_ref().unwrap().mode);
    }

    #[test]
    fn shown_discards_previous_snapshot_and_invalidates_old_query() {
        let config = crate::config::Config::default();
        let notify = Notify::new();
        let icons = IconCache::new(config.clone(), notify.clone());
        let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
        {
            let mut current = state.0.lock().unwrap();
            current.latest_id = 3;
            current.snapshot = Some(Snapshot {
                id: 3,
                mode: true,
                items: vec![item("previous")],
            });
        }
        let mut host = Host {
            name: "shown-test",
            command: Vec::new(),
            directory: PathBuf::from("."),
            bundled_dir: None,
            settings: serde_json::json!({}),
            notify,
            icons,
            state: state.clone(),
            next_id: 3,
            last_spawn: Some(Instant::now()),
            running: None,
        };

        host.shown();

        assert!(host.snapshot().is_none());
        assert_eq!(host.latest_id(), 4);
        assert!(!accept_results(&state, 0, 3, vec![item("late previous")]));
        assert!(host.snapshot().is_none());
    }

    #[test]
    fn asks_the_process_for_text_targets_and_runs_a_text_action() {
        let config = crate::config::Config::default();
        let notify = Notify::new();
        let icons = IconCache::new(config.clone(), notify.clone());
        let script = r#"while read -r line; do case "$line" in
            *text_targets*) echo '{"type":"targets","id":1,"items":[{"key":"nl","title":"Dutch"}]}';;
            *'"target":"nl"'*) echo '{"type":"done","effect":"query","query":"tr:nl hi"}';;
            *text_action*) echo '{"type":"done"}';;
        esac; done"#;
        let manifest = Manifest {
            name: "text-actions",
            title: "Text actions",
            path: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            exec: Some(vec!["sh".into(), "-c".into(), script.into()]),
            search: false,
            mode: false,
            layout: crate::providers::Layout::List,
            placeholder: None,
            commands: Vec::new(),
            text_actions: Vec::new(),
            settings: serde_json::json!({}),
        };
        let mut host = Host::new(&manifest, notify, icons, None).unwrap();

        let targets = host.text_targets("to", "hi").unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(
            (targets[0].key.as_str(), targets[0].title.as_str()),
            ("nl", "Dutch")
        );
        assert_eq!(targets[0].detail, "");

        let done = host.text_action("to", "hi", Some("nl")).unwrap();
        assert_eq!(done.effect.as_deref(), Some("query"));
        assert_eq!(done.query.as_deref(), Some("tr:nl hi"));
        let done = host.text_action("to", "hi", None).unwrap();
        assert_eq!(done.effect, None);
    }

    #[test]
    fn respawns_after_child_exit_while_grandchild_holds_stdout() {
        let config = crate::config::Config::default();
        let notify = Notify::new();
        let icons = IconCache::new(config.clone(), notify.clone());
        let manifest = Manifest {
            name: "sleeping-grandchild",
            title: "Sleeping grandchild",
            path: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
            exec: Some(vec!["sh".into(), "-c".into(), "sleep 30 & exit 0".into()]),
            search: false,
            mode: false,
            layout: crate::providers::Layout::List,
            placeholder: None,
            commands: Vec::new(),
            text_actions: Vec::new(),
            settings: serde_json::json!({}),
        };
        let mut host = Host::new(&manifest, notify, icons, None).unwrap();
        let first_pid = host.running.as_ref().unwrap().pid;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if host
                .running
                .as_mut()
                .unwrap()
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .unwrap()
                .is_some()
            {
                break;
            }
            assert!(Instant::now() < deadline, "extension child did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(host.running.as_ref().unwrap().alive.load(Ordering::Acquire));

        host.ensure_running();
        assert!(host.running.is_none());

        host.last_spawn = Some(Instant::now() - RESTART_INTERVAL);
        host.ensure_running();
        assert_ne!(host.running.as_ref().unwrap().pid, first_pid);
    }

    #[test]
    fn dropping_running_process_reaps_an_exited_child() {
        let child = Command::new("sh")
            .args(["-c", "exit 0"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let wait_result = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        assert_eq!(wait_result, 0);

        drop(RunningProcess {
            child: Some(child),
            pid,
            alive: Arc::new(AtomicBool::new(false)),
            sender: mpsc::channel().0,
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            let wait_result = unsafe {
                libc::waitid(
                    libc::P_PID,
                    pid as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if wait_result == -1 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                assert_eq!(error.raw_os_error(), Some(libc::ECHILD));
                break;
            }
            assert!(Instant::now() < deadline, "extension child was not reaped");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn resolves_bundled_executable_before_path() {
        let extension_dir = Path::new("/home/user/extensions/hello");
        let exe_dir = Path::new("/opt/flint/bin");
        let bundled = exe_dir.join("flint-ext-hello");

        assert_eq!(
            resolve_executable(
                "flint-ext-hello",
                extension_dir,
                Some(exe_dir),
                |candidate| candidate == bundled
            ),
            bundled
        );
        assert_eq!(
            resolve_executable("flint-ext-hello", extension_dir, Some(exe_dir), |_| false),
            PathBuf::from("flint-ext-hello")
        );
        assert_eq!(
            resolve_executable("bin/hello", extension_dir, Some(exe_dir), |_| panic!(
                "relative paths with a slash do not use the exe directory"
            )),
            extension_dir.join("bin/hello")
        );
        assert_eq!(
            resolve_executable("/usr/bin/hello", extension_dir, Some(exe_dir), |_| panic!(
                "absolute paths do not use the exe directory"
            )),
            PathBuf::from("/usr/bin/hello")
        );
    }

    #[test]
    fn python_path_prepends_lib_beside_the_extensions_directory() {
        let bundled_dir = Path::new("/opt/flint/share/flint/extensions");
        let path = python_path(Some(bundled_dir)).unwrap();
        let paths = std::env::split_paths(&path).collect::<Vec<_>>();

        assert_eq!(paths.first(), Some(&bundled_dir.join("lib")));
    }

    #[test]
    fn image_copy_requires_absolute_path_image_mime_and_small_file() {
        assert!(valid_image_copy(
            Path::new("/tmp/preview.gif"),
            "image/gif",
            MAX_IMAGE_COPY_BYTES
        ));
        assert!(!valid_image_copy(Path::new("preview.gif"), "image/gif", 1));
        assert!(!valid_image_copy(
            Path::new("/tmp/preview.gif"),
            "application/gif",
            1
        ));
        assert!(!valid_image_copy(
            Path::new("/tmp/preview.gif"),
            "image/gif; charset=utf-8",
            1
        ));
        assert!(!valid_image_copy(
            Path::new("/tmp/preview.gif"),
            "image/gif",
            MAX_IMAGE_COPY_BYTES + 1
        ));
    }
}
