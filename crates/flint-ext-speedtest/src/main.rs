//! Measures internet speed against Cloudflare's speed endpoints and reports it live.

use std::io::Read;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use flint_extension::{Action, Effect, Extension, Handle, Item, Value, run};

const ENDPOINT: &str = "https://speed.cloudflare.com";
const PING_BYTES: u64 = 1_000;
const PING_TRIES: usize = 3;
const DOWNLOAD_BYTES: u64 = 10_000_000;
const UPLOAD_BYTES: u64 = 5_000_000;
const PING_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(60);
const KEY: &str = "speedtest";
const COPY: &str = "copy";
const CANCEL: &str = "cancel";

static TRANSFERS: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(TRANSFER_TIMEOUT))
        .build()
        .new_agent()
});
static PINGS: LazyLock<ureq::Agent> = LazyLock::new(|| {
    ureq::Agent::config_builder()
        .timeout_global(Some(PING_TIMEOUT))
        .build()
        .new_agent()
});

#[derive(Clone, Debug, Default, PartialEq)]
struct Speeds {
    ping: Option<Duration>,
    download: Option<f64>,
    upload: Option<f64>,
}

impl Speeds {
    fn megabits(bits_per_second: f64) -> String {
        format!("{:.0} Mbps", bits_per_second / 1e6)
    }

    fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(ping) = self.ping {
            parts.push(format!("Ping {} ms", ping.as_millis()));
        }
        if let Some(download) = self.download {
            parts.push(format!("Download {}", Self::megabits(download)));
        }
        if let Some(upload) = self.upload {
            parts.push(format!("Upload {}", Self::megabits(upload)));
        }
        parts.join(" · ")
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
enum Status {
    #[default]
    Idle,
    MeasuringPing,
    MeasuringDownload(Speeds),
    MeasuringUpload(Speeds),
    Done(Speeds),
    Failed(String, Speeds),
}

#[derive(Default)]
struct State {
    generation: u64,
    status: Status,
    cancel: Option<mpsc::Sender<()>>,
}

impl State {
    fn row(&self) -> Item {
        let item = Item::new(KEY, "Speed Test").icon("network-wireless-symbolic");
        match &self.status {
            Status::Idle => item
                .detail("Measure ping, download and upload")
                .add_action(Action::new("default", "Run Speed Test")),
            Status::MeasuringPing => item
                .detail("Measuring ping…")
                .add_action(Action::new(CANCEL, "Cancel")),
            Status::MeasuringDownload(result) => item
                .detail(format!("{} · measuring download…", result.summary()))
                .add_action(Action::new(CANCEL, "Cancel")),
            Status::MeasuringUpload(result) => item
                .detail(format!("{} · measuring upload…", result.summary()))
                .add_action(Action::new(CANCEL, "Cancel")),
            Status::Done(result) => item
                .detail(result.summary())
                .add_action(Action::new(COPY, "Copy Results"))
                .add_action(Action::new("default", "Run Again")),
            Status::Failed(error, result) => {
                let detail = if result.summary().is_empty() {
                    error.clone()
                } else {
                    format!("{} · {error}", result.summary())
                };
                item.detail(detail)
                    .add_action(Action::new("default", "Run Again"))
            }
        }
    }
}

/// Transfers `bytes` down (no payload) or up (payload) and returns how many bytes were moved
/// and how long it took.
fn transfer(
    agent: &ureq::Agent,
    bytes: u64,
    payload: Option<&[u8]>,
) -> Result<(u64, Duration), String> {
    let start = Instant::now();
    let result = match payload {
        None => {
            let mut response = agent
                .get(format!("{ENDPOINT}/__down?bytes={bytes}"))
                .call()
                .map_err(|error| error.to_string())?;
            let mut moved = 0u64;
            let mut reader = response.body_mut().as_reader();
            let mut buffer = [0u8; 65536];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) => break Ok(()),
                    Ok(n) => moved += n as u64,
                    Err(error) => break Err(error.to_string()),
                }
            }
            .map(|()| moved)
        }
        Some(payload) => agent
            .post(format!("{ENDPOINT}/__up"))
            .send(payload)
            .map_err(|error| error.to_string())
            .map(|_| payload.len() as u64),
    };
    result.map(|moved| (moved, start.elapsed()))
}

fn measure_ping() -> Result<Duration, String> {
    let mut best: Option<Duration> = None;
    let mut last_error = String::new();
    for _ in 0..PING_TRIES {
        match transfer(&PINGS, PING_BYTES, None) {
            Ok((_, elapsed)) => best = Some(best.map_or(elapsed, |b| b.min(elapsed))),
            Err(error) => last_error = error,
        }
    }
    best.ok_or(last_error)
}

fn measure_download() -> Result<f64, String> {
    transfer(&TRANSFERS, DOWNLOAD_BYTES, None)
        .map(|(bytes, elapsed)| bytes as f64 * 8.0 / elapsed.as_secs_f64())
}

fn measure_upload() -> Result<f64, String> {
    let payload = vec![0u8; UPLOAD_BYTES as usize];
    transfer(&TRANSFERS, UPLOAD_BYTES, Some(&payload))
        .map(|(bytes, elapsed)| bytes as f64 * 8.0 / elapsed.as_secs_f64())
}

struct Job {
    generation: u64,
    receiver: Receiver<()>,
}

impl Job {
    fn run(
        self,
        state: &Mutex<State>,
        ping: impl Fn() -> Result<Duration, String>,
        download: impl Fn() -> Result<f64, String>,
        upload: impl Fn() -> Result<f64, String>,
        mut changed: impl FnMut(),
    ) {
        macro_rules! phase {
            ($status:expr, $measure:expr, $apply:expr) => {
                if self.receiver.recv_timeout(Duration::ZERO) != Err(RecvTimeoutError::Timeout) {
                    return;
                }
                let measured = $measure();
                {
                    let mut state = state.lock().unwrap();
                    if state.generation != self.generation {
                        return;
                    }
                    match measured {
                        Ok(value) => {
                            let mut result = match state.status.clone_result() {
                                Some(result) => result,
                                None => Speeds::default(),
                            };
                            $apply(&mut result, value);
                            state.status = $status(result);
                        }
                        Err(error) => {
                            let result = state.status.clone_result().unwrap_or_default();
                            state.status = Status::Failed(error, result);
                            changed();
                            return;
                        }
                    }
                }
                changed();
            };
        }

        phase!(Status::MeasuringDownload, ping, |r: &mut Speeds, v| {
            r.ping = Some(v)
        });
        phase!(Status::MeasuringUpload, download, |r: &mut Speeds, v| {
            r.download = Some(v)
        });
        phase!(Status::Done, upload, |r: &mut Speeds, v| {
            r.upload = Some(v)
        });
    }
}

impl Status {
    fn clone_result(&self) -> Option<Speeds> {
        match self {
            Status::MeasuringDownload(r)
            | Status::MeasuringUpload(r)
            | Status::Done(r)
            | Status::Failed(_, r) => Some(r.clone()),
            _ => None,
        }
    }
}

#[derive(Default)]
struct SpeedTest {
    handle: Option<Handle>,
    state: Arc<Mutex<State>>,
}

impl Extension for SpeedTest {
    fn init(&mut self, _settings: &Value, handle: Handle) {
        self.handle = Some(handle);
    }

    fn query(&mut self, query: &str, mode: bool) -> Vec<Item> {
        if !mode {
            let query = query.trim().to_lowercase();
            let compact = query.replace(' ', "");
            if compact.len() < 2 || !"speedtest".starts_with(&compact) {
                return Vec::new();
            }
        }
        vec![self.state.lock().unwrap().row().score(300.0)]
    }

    fn run_action(&mut self, key: &str, action: &str) -> Effect {
        if key != KEY {
            return Effect::Stay;
        }
        let Some(handle) = self.handle.clone() else {
            return Effect::Stay;
        };
        match action {
            COPY => {
                let state = self.state.lock().unwrap();
                if let Status::Done(result) = &state.status {
                    handle.copy(&result.summary(), false);
                    return Effect::Hide;
                }
                Effect::Stay
            }
            CANCEL => {
                let mut state = self.state.lock().unwrap();
                if let Some(cancel) = state.cancel.take() {
                    let _ = cancel.send(());
                }
                state.generation += 1;
                state.status = Status::Idle;
                drop(state);
                handle.changed();
                Effect::Stay
            }
            "default" => {
                let (sender, receiver) = mpsc::channel();
                let generation = {
                    let mut state = self.state.lock().unwrap();
                    if let Some(cancel) = state.cancel.take() {
                        let _ = cancel.send(());
                    }
                    state.generation += 1;
                    state.cancel = Some(sender);
                    state.status = Status::MeasuringPing;
                    state.generation
                };
                handle.changed();
                let state = self.state.clone();
                thread::spawn(move || {
                    Job {
                        generation,
                        receiver,
                    }
                    .run(
                        &state,
                        measure_ping,
                        measure_download,
                        measure_upload,
                        move || handle.changed(),
                    )
                });
                Effect::Stay
            }
            _ => Effect::Stay,
        }
    }
}

fn main() {
    #[expect(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    run(SpeedTest::default());
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn matches_speed_queries_in_main_search_only() {
        let mut test = SpeedTest::default();
        assert_eq!(test.query("speed", false).len(), 1);
        assert_eq!(test.query("speed test", false).len(), 1);
        assert_eq!(test.query("sp", false).len(), 1);
        assert_eq!(test.query("s", false).len(), 0);
        assert_eq!(test.query("test", false).len(), 0);
        assert_eq!(test.query("fast", false).len(), 0);
        assert_eq!(test.query("anything", true).len(), 1);
    }

    #[test]
    fn summarizes_partial_results() {
        let mut result = Speeds::default();
        assert!(result.summary().is_empty());
        result.ping = Some(Duration::from_millis(12));
        assert_eq!(result.summary(), "Ping 12 ms");
        result.download = Some(480e6);
        result.upload = Some(39e6);
        assert_eq!(
            result.summary(),
            "Ping 12 ms · Download 480 Mbps · Upload 39 Mbps"
        );
    }

    #[test]
    fn job_fills_in_each_phase_and_finishes() {
        let state = Mutex::new(State {
            generation: 1,
            status: Status::MeasuringPing,
            cancel: None,
        });
        let (_sender, receiver) = mpsc::channel();
        let mut changes = 0;
        Job {
            generation: 1,
            receiver,
        }
        .run(
            &state,
            || Ok(Duration::from_millis(12)),
            || Ok(480e6),
            || Ok(39e6),
            || changes += 1,
        );
        assert_eq!(changes, 3);
        let status = &state.lock().unwrap().status;
        assert_eq!(
            status,
            &Status::Done(Speeds {
                ping: Some(Duration::from_millis(12)),
                download: Some(480e6),
                upload: Some(39e6),
            })
        );
    }

    #[test]
    fn a_failed_phase_keeps_what_was_measured() {
        let state = Mutex::new(State {
            generation: 1,
            status: Status::MeasuringPing,
            cancel: None,
        });
        let (_sender, receiver) = mpsc::channel();
        Job {
            generation: 1,
            receiver,
        }
        .run(
            &state,
            || Ok(Duration::from_millis(12)),
            || Err("offline".into()),
            || unreachable!(),
            || {},
        );
        let status = &state.lock().unwrap().status;
        assert_eq!(
            status,
            &Status::Failed(
                "offline".into(),
                Speeds {
                    ping: Some(Duration::from_millis(12)),
                    ..Speeds::default()
                }
            )
        );
        let row = State {
            generation: 1,
            status: status.clone(),
            cancel: None,
        }
        .row();
        assert_eq!(row.actions.len(), 1);
    }
}
