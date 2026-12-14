//! Measures internet speed against Cloudflare's speed endpoints and reports it live.

use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use flint_extension::{Action, Effect, Extension, Handle, Item, Value, run};

const ENDPOINT: &str = "https://speed.cloudflare.com";
const PING_TRIES: usize = 8;
// Measure over a short time window: long enough for TCP ramp-up, short enough that
// repeated runs stay under Cloudflare's per-IP volume cap.
const DOWNLOAD_WINDOW: Duration = Duration::from_secs(5);
/// Start of the download window left out of the rate: the connections are still being
/// set up and speeding up then.
const DOWNLOAD_WARMUP: Duration = Duration::from_millis(1500);
const UPLOAD_WINDOW: Duration = Duration::from_secs(5);
// Start small so slow uplinks finish a chunk inside the window, then double up to a cap
// so fast links are not all round trips.
const UPLOAD_CHUNK_MIN: usize = 64_000;
const UPLOAD_CHUNK_MAX: usize = 16_000_000;
// Asked for up front per request; reading stops at the window, so fast links never
// receive it all. (Cloudflare rejects larger requests with 403.)
const DOWNLOAD_BYTES: u64 = 50_000_000;
const PING_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(30);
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
    stop: Option<Arc<AtomicBool>>,
}

const PING_KEY: &str = "speedtest:ping";
const DOWNLOAD_KEY: &str = "speedtest:download";
const UPLOAD_KEY: &str = "speedtest:upload";

/// One metric row: its value, or "measuring…" while the job is there or further.
fn metric_row(
    key: &str,
    title: &str,
    icon: &str,
    value: Option<String>,
    measuring: bool,
    _summary: &str,
) -> Item {
    let detail = match (value, measuring) {
        (Some(value), _) => value,
        (None, true) => "measuring…".into(),
        (None, false) => "not measured".into(),
    };
    let item = Item::new(key, title).icon(icon).detail(detail).action(COPY);
    if measuring {
        item.add_action(Action::new(CANCEL, "Cancel"))
    } else {
        item.add_action(Action::new(COPY, format!("Copy {title}")))
    }
    .kind("Speed test")
}

impl State {
    fn rows(&self) -> Vec<Item> {
        let row = self.row();
        let (speeds, measuring) = match &self.status {
            Status::MeasuringPing => (Speeds::default(), true),
            Status::MeasuringDownload(speeds)
            | Status::MeasuringUpload(speeds)
            | Status::Done(speeds)
            | Status::Failed(_, speeds) => (
                speeds.clone(),
                !matches!(self.status, Status::Done(_) | Status::Failed(..)),
            ),
            Status::Idle => return vec![row],
        };
        let summary = speeds.summary();
        let phase = match &self.status {
            Status::MeasuringPing => 0,
            Status::MeasuringDownload(_) => 1,
            _ => 2,
        };
        vec![
            row,
            metric_row(
                PING_KEY,
                "Ping",
                "network-wireless-symbolic",
                speeds.ping.map(|ping| format!("{} ms", ping.as_millis())),
                measuring && phase <= 0,
                &summary,
            ),
            metric_row(
                DOWNLOAD_KEY,
                "Download",
                "network-wireless-symbolic",
                speeds.download.map(Speeds::megabits),
                measuring && phase <= 1,
                &summary,
            ),
            metric_row(
                UPLOAD_KEY,
                "Upload",
                "network-wireless-symbolic",
                speeds.upload.map(Speeds::megabits),
                measuring && phase <= 2,
                &summary,
            ),
        ]
    }

    fn row(&self) -> Item {
        let item = Item::new(KEY, "Speed Test").icon("network-wireless-symbolic");
        match &self.status {
            Status::Idle => item
                .detail("Measure ping, download and upload")
                .add_action(Action::new("default", "Run Speed Test")),
            Status::MeasuringPing => item
                .detail("Measuring ping…")
                .add_action(Action::new(CANCEL, "Cancel")),
            Status::MeasuringDownload(_) => item
                .detail("Measuring download…")
                .add_action(Action::new(CANCEL, "Cancel")),
            Status::MeasuringUpload(_) => item
                .detail("Measuring upload…")
                .add_action(Action::new(CANCEL, "Cancel")),
            Status::Done(_) => item
                .detail("Done")
                .add_action(Action::new("default", "Run Again"))
                .add_action(Action::new(COPY, "Copy Results")),
            Status::Failed(error, _) => item
                .detail(error.clone())
                .add_action(Action::new("default", "Run Again")),
        }
    }
}

fn cancelled(stop: &AtomicBool) -> bool {
    stop.load(Ordering::Relaxed)
}

fn transfer_error(error: ureq::Error) -> String {
    if matches!(error, ureq::Error::StatusCode(429)) {
        return "rate limited by Cloudflare — wait a few minutes and try again".into();
    }
    error.to_string()
}

/// Downloads on a few connections at once until the window ends or the measurement is
/// cancelled: one response is too short to measure a fast link, so each connection asks
/// for the next as soon as the previous body ends.
fn download_transfer(stop: &Arc<AtomicBool>) -> Result<(u64, Duration), String> {
    const CONNECTIONS: usize = 4;
    let start = Instant::now();
    let moved = Arc::new(AtomicU64::new(0));
    let first_error = Arc::new(Mutex::new(None::<String>));
    let mut joins = Vec::new();
    for _ in 0..CONNECTIONS {
        let moved = moved.clone();
        let first_error = first_error.clone();
        let stop = stop.clone();
        joins.push(thread::spawn(move || {
            let mut buffer = [0u8; 65536];
            'requests: loop {
                if cancelled(&stop) || start.elapsed() >= DOWNLOAD_WINDOW {
                    break;
                }
                let mut response = match TRANSFERS
                    .get(format!("{ENDPOINT}/__down?bytes={DOWNLOAD_BYTES}"))
                    .call()
                {
                    Ok(response) => response,
                    Err(error) => {
                        let mut first = first_error.lock().unwrap();
                        if first.is_none() {
                            *first = Some(transfer_error(error));
                        }
                        break;
                    }
                };
                let mut reader = response.body_mut().as_reader();
                loop {
                    if cancelled(&stop) || start.elapsed() >= DOWNLOAD_WINDOW {
                        break 'requests;
                    }
                    match reader.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            moved.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Err(error) => {
                            let mut first = first_error.lock().unwrap();
                            if first.is_none() {
                                *first = Some(error.to_string());
                            }
                            break 'requests;
                        }
                    }
                }
            }
        }));
    }
    // Wait out the warm-up here, then count only what moves after it.
    while start.elapsed() < DOWNLOAD_WARMUP
        && !cancelled(stop)
        && !joins.iter().all(|j| j.is_finished())
    {
        thread::sleep(Duration::from_millis(10));
    }
    let warm = (moved.load(Ordering::Relaxed), start.elapsed());
    for join in joins {
        let _ = join.join();
    }
    let total = (moved.load(Ordering::Relaxed), start.elapsed());
    if total.0 == 0 {
        match first_error.lock().unwrap().take() {
            Some(error) => Err(error),
            None => Ok(total),
        }
    } else {
        Ok(after_warmup(warm, total))
    }
}

/// The bytes and time after the warm-up, or the whole transfer when it ended too soon
/// after the warm-up to give a rate.
fn after_warmup(warm: (u64, Duration), total: (u64, Duration)) -> (u64, Duration) {
    let rest = total.1.saturating_sub(warm.1);
    if rest < Duration::from_secs(1) || total.0 <= warm.0 {
        total
    } else {
        (total.0 - warm.0, rest)
    }
}

/// The time the server reports having spent on a request, from its Server-Timing headers.
fn server_time(response: &ureq::http::Response<ureq::Body>) -> Duration {
    let millis: f64 = response
        .headers()
        .get_all("server-timing")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(server_millis)
        .sum();
    Duration::from_secs_f64(millis / 1000.0)
}

fn server_millis(header: &str) -> f64 {
    header
        .split([',', ';'])
        .filter_map(|part| part.trim().strip_prefix("dur=")?.parse::<f64>().ok())
        .sum()
}

/// Uploads chunks on a few connections at once until the window ends or the measurement
/// is cancelled: on high-latency links the gaps between chunks overlap instead of adding up.
fn upload_transfer(stop: &Arc<AtomicBool>) -> Result<(u64, Duration), String> {
    const CONNECTIONS: usize = 4;
    let start = Instant::now();
    let moved = Arc::new(AtomicU64::new(0));
    let first_error = Arc::new(Mutex::new(None::<String>));
    let mut joins = Vec::new();
    for _ in 0..CONNECTIONS {
        let moved = moved.clone();
        let first_error = first_error.clone();
        let stop = stop.clone();
        joins.push(thread::spawn(move || {
            let mut chunk = UPLOAD_CHUNK_MIN;
            let mut sent = 0u64;
            let mut transfer = Duration::ZERO;
            let payload = vec![0u8; UPLOAD_CHUNK_MAX];
            loop {
                let elapsed = start.elapsed();
                if cancelled(&stop) || elapsed >= UPLOAD_WINDOW {
                    break;
                }
                // Size the next chunk to what this connection can still finish inside
                // the window, so the result is not held up by a late full-size POST.
                // The rate comes from time inside completed POSTs alone, so connection
                // setup does not end the transfer early.
                if sent > 0 {
                    let rate = sent as f64 / transfer.as_secs_f64();
                    let left = (UPLOAD_WINDOW - elapsed).as_secs_f64();
                    chunk = chunk.min((rate * left) as usize);
                    if chunk < UPLOAD_CHUNK_MIN {
                        break;
                    }
                }
                let post = Instant::now();
                match TRANSFERS
                    .post(format!("{ENDPOINT}/__up"))
                    .send(&payload[..chunk])
                {
                    Ok(_) => {
                        transfer += post.elapsed();
                        sent += chunk as u64;
                        moved.fetch_add(chunk as u64, Ordering::Relaxed);
                        chunk = (chunk * 2).min(UPLOAD_CHUNK_MAX);
                    }
                    Err(error) => {
                        let mut first = first_error.lock().unwrap();
                        if first.is_none() {
                            *first = Some(transfer_error(error));
                        }
                        break;
                    }
                }
            }
        }));
    }
    for join in joins {
        let _ = join.join();
    }
    let moved = moved.load(Ordering::Relaxed);
    if moved == 0 {
        match first_error.lock().unwrap().take() {
            Some(error) => Err(error),
            None => Ok((0, start.elapsed())),
        }
    } else {
        Ok((moved, start.elapsed()))
    }
}

/// The round trip to the server: the time to an empty response on a connection that is
/// already open, less the time the server says it spent on it.
fn measure_ping(stop: &AtomicBool) -> Result<Duration, String> {
    let mut best: Option<Duration> = None;
    let mut last_error = String::new();
    for _ in 0..PING_TRIES {
        if cancelled(stop) {
            break;
        }
        let start = Instant::now();
        match PINGS.get(format!("{ENDPOINT}/__down?bytes=0")).call() {
            Ok(response) => {
                let elapsed = start.elapsed().saturating_sub(server_time(&response));
                best = Some(best.map_or(elapsed, |b| b.min(elapsed)));
            }
            Err(error) => last_error = transfer_error(error),
        }
    }
    best.ok_or(last_error)
}

fn measure_download(stop: &Arc<AtomicBool>) -> Result<f64, String> {
    download_transfer(stop).map(|(bytes, elapsed)| bytes as f64 * 8.0 / elapsed.as_secs_f64())
}

fn measure_upload(stop: &Arc<AtomicBool>) -> Result<f64, String> {
    upload_transfer(stop).map(|(bytes, elapsed)| bytes as f64 * 8.0 / elapsed.as_secs_f64())
}

struct Job {
    generation: u64,
    stop: Arc<AtomicBool>,
}

impl Job {
    fn run(
        self,
        state: &Mutex<State>,
        ping: impl Fn(&AtomicBool) -> Result<Duration, String>,
        download: impl Fn(&Arc<AtomicBool>) -> Result<f64, String>,
        upload: impl Fn(&Arc<AtomicBool>) -> Result<f64, String>,
        mut changed: impl FnMut(),
    ) {
        macro_rules! phase {
            ($status:expr, $measure:expr, $apply:expr) => {
                if cancelled(&self.stop) {
                    return;
                }
                let measured = $measure(&self.stop);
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
        self.state
            .lock()
            .unwrap()
            .rows()
            .into_iter()
            .enumerate()
            .map(|(index, row)| row.score(300.0 - index as f32))
            .collect()
    }

    fn run_action(&mut self, key: &str, action: &str) -> Effect {
        if key != KEY && key != PING_KEY && key != DOWNLOAD_KEY && key != UPLOAD_KEY {
            return Effect::Stay;
        }
        let Some(handle) = self.handle.clone() else {
            return Effect::Stay;
        };
        match action {
            COPY => {
                let state = self.state.lock().unwrap();
                let text = match key {
                    KEY => match &state.status {
                        Status::Done(result) | Status::Failed(_, result)
                            if !result.summary().is_empty() =>
                        {
                            result.summary()
                        }
                        _ => return Effect::Stay,
                    },
                    _ => {
                        let Some(speeds) = state.status.clone_result() else {
                            return Effect::Stay;
                        };
                        let value = match key {
                            PING_KEY => speeds.ping.map(|ping| format!("{} ms", ping.as_millis())),
                            DOWNLOAD_KEY => speeds.download.map(Speeds::megabits),
                            UPLOAD_KEY => speeds.upload.map(Speeds::megabits),
                            _ => None,
                        };
                        match value {
                            Some(value) => value,
                            None => return Effect::Stay,
                        }
                    }
                };
                handle.copy(&text, false);
                Effect::Hide
            }
            CANCEL => {
                let mut state = self.state.lock().unwrap();
                if let Some(stop) = state.stop.take() {
                    stop.store(true, Ordering::Relaxed);
                }
                state.generation += 1;
                state.status = Status::Idle;
                drop(state);
                handle.changed();
                Effect::Stay
            }
            "default" => {
                let (generation, stop) = {
                    let mut state = self.state.lock().unwrap();
                    if let Some(stop) = state.stop.take() {
                        stop.store(true, Ordering::Relaxed);
                    }
                    state.generation += 1;
                    let stop = Arc::new(AtomicBool::new(false));
                    state.stop = Some(stop.clone());
                    state.status = Status::MeasuringPing;
                    (state.generation, stop)
                };
                handle.changed();
                let state = self.state.clone();
                thread::spawn(move || {
                    Job { generation, stop }.run(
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
    fn reads_the_servers_own_time() {
        assert_eq!(
            server_millis("cfSpeedEdge;dur=4, cfSpeedWorker;dur=21.5"),
            25.5
        );
        assert_eq!(server_millis("cfL4;desc=\"?proto=TCP&rtt=6448\""), 0.0);
    }

    #[test]
    fn leaves_the_warm_up_out_of_the_rate() {
        let s = Duration::from_secs;
        assert_eq!(after_warmup((100, s(1)), (900, s(5))), (800, s(4)));
        assert_eq!(
            after_warmup((100, s(1)), (150, Duration::from_millis(1200))),
            (150, Duration::from_millis(1200))
        );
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
            stop: None,
        });
        let mut changes = 0;
        Job {
            generation: 1,
            stop: Arc::new(AtomicBool::new(false)),
        }
        .run(
            &state,
            |_| Ok(Duration::from_millis(12)),
            |_| Ok(480e6),
            |_| Ok(39e6),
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
            stop: None,
        });
        Job {
            generation: 1,
            stop: Arc::new(AtomicBool::new(false)),
        }
        .run(
            &state,
            |_| Ok(Duration::from_millis(12)),
            |_| Err("offline".into()),
            |_| panic!("a failed phase ends the measurement"),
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
        let rows = State {
            generation: 1,
            status: status.clone(),
            stop: None,
        }
        .rows();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].title, "Ping");
        let row = State {
            generation: 1,
            status: status.clone(),
            stop: None,
        }
        .row();
        assert_eq!(row.actions.len(), 1);
    }
}
