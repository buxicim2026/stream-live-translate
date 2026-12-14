//! Pipeline: capture audio -> VAD/music filter -> LLM provider.
//!
//! Data flow:
//!
//!   audio_capturer --[raw pcm]--> mpsc raw_rx --vad_filter--> mpsc speech_rx --> LLM
//!
//! The VAD filter is a small task that buffers raw PCM frames, runs an
//! energy + spectral-flatness test, and only forwards speech segments to
//! the LLM.  We also keep a per-frame RMS in a shared ring buffer so the
//! admin panel can render a live "input level" meter.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use parking_lot::Mutex;
use tokio::sync::{mpsc, Notify};
use tracing::{info, warn};

use crate::audio::AudioCapturer;
use crate::vad::{SegmentKind, Vad};
use crate::AppState;

const PCM_CHANNEL_CAPACITY: usize = 256;

pub struct PipelineHandle {
    inner: Arc<Mutex<Option<PipelineInner>>>,
    shutdown: tokio::sync::watch::Sender<bool>,
    pub shutdown_rx: tokio::sync::watch::Receiver<bool>,
    /// Wakes `watch()` immediately when a restart is requested (admin
    /// "restart", config save, or LLM session ended). Without this the
    /// run-loop only noticed a restart on its 2-second tick, so speech right
    /// after "重启管线" was dropped and a freshly started pipeline looked
    /// like it did nothing.
    restart_notify: Notify,
    /// Set by the LLM task when its session ends on its own (server close,
    /// network error, provider failure) while the pipeline is still alive.
    llm_ended: AtomicBool,
    /// True when that LLM session ended within seconds of connecting -> the
    /// run-loop backs off instead of reconnecting in a hot loop.
    llm_fast_failure: AtomicBool,
}

struct PipelineInner {
    _capturer: Option<AudioCapturer>,
    /// Present in `obs_filter` mode; unregisters the ingest sender on drop.
    _ingest_guard: Option<crate::ingest::Registration>,
    _llm_task: tokio::task::JoinHandle<()>,
    _vad_task: tokio::task::JoinHandle<()>,
    _audio_task: tokio::task::JoinHandle<()>,
    /// Cleared when this pipeline generation is torn down. The LLM task
    /// checks it so an intentional restart (abort) is not mistaken for a
    /// session failure that should trigger another restart.
    alive: Arc<AtomicBool>,
}

impl Drop for PipelineInner {
    fn drop(&mut self) {
        // Mark dead BEFORE aborting so a task that is winding down does not
        // ask for a pipeline restart.
        self.alive.store(false, Ordering::SeqCst);
        // Dropping a JoinHandle only detaches the task; without abort() the
        // old LLM/audio tasks (and the open WebSocket session) would leak
        // and keep running across restarts.
        self._llm_task.abort();
        self._audio_task.abort();
        self._vad_task.abort();
    }
}

impl PipelineHandle {
    pub fn new() -> Self {
        let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
        Self {
            inner: Arc::new(Mutex::new(None)),
            shutdown,
            shutdown_rx,
            restart_notify: Notify::new(),
            llm_ended: AtomicBool::new(false),
            llm_fast_failure: AtomicBool::new(false),
        }
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().is_some()
    }

    /// Stop the current run; the run-loop wakes up immediately and starts a
    /// fresh pipeline with the (possibly updated) config. Used by /api/restart,
    /// by the config-change watcher and when the LLM session dies.
    pub async fn restart(&self) {
        self.clear_inner();
        self.restart_notify.notify_one();
    }

    /// Drop the active pipeline generation, if any (aborts its tasks and
    /// releases its ingest registration).
    fn clear_inner(&self) {
        let mut guard = self.inner.lock();
        if let Some(inner) = guard.take() {
            drop(inner);
        }
    }

    fn mark_llm_ended(&self, fast_failure: bool) {
        self.llm_ended.store(true, Ordering::SeqCst);
        self.llm_fast_failure.store(fast_failure, Ordering::SeqCst);
        self.restart_notify.notify_one();
    }

    fn take_llm_ended(&self) -> (bool, bool) {
        let ended = self.llm_ended.swap(false, Ordering::SeqCst);
        let fast = self.llm_fast_failure.swap(false, Ordering::SeqCst);
        (ended, fast)
    }

    /// Permanent shutdown (process exit). The outer run-loop sees the
    /// shutdown flag and terminates for good.
    pub async fn shutdown(&self) {
        let _ = self.shutdown.send(true);
        self.clear_inner();
        self.restart_notify.notify_one();
    }
}

pub fn spawn(state: Arc<AppState>, config_path: std::path::PathBuf) {
    let handle = state.pipeline.clone();
    let state_clone = state.clone();
    tokio::spawn(async move {
        run(state_clone, config_path, handle).await;
    });
}

async fn run(
    state: Arc<AppState>,
    _config_path: std::path::PathBuf,
    handle: Arc<PipelineHandle>,
) {
    let mut backoff = Duration::from_secs(2);
    loop {
        if *handle.shutdown_rx.borrow() {
            return;
        }
        // Drop any stale generation first: its ingest guard must be released
        // before the new pipeline registers its own sender channel.
        handle.clear_inner();
        let result = try_start(&state, &handle).await;
        match result {
            Ok(()) => {
                info!("pipeline started cleanly");
                // Clear any stale error from a previous failed attempt so
                // the admin panel shows a healthy state.
                state.status.write().last_error = None;
            }
            Err(e) => {
                warn!(error = %e, "pipeline failed");
                {
                    let mut s = state.status.write();
                    // {:#} flattens the full anyhow cause chain so the admin
                    // panel shows e.g. "connect to qwen realtime: HTTP 401".
                    s.last_error = Some(format!("{e:#}"));
                    s.audio_active = false;
                    s.llm_connected = false;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(Duration::from_secs(10));
                continue;
            }
        }
        let exit = watch(&state, &handle).await;
        let (llm_ended, llm_fast_failure) = handle.take_llm_ended();
        handle.clear_inner();
        if matches!(exit, WatchExit::Shutdown) || *handle.shutdown_rx.borrow() {
            return;
        }
        if llm_ended && llm_fast_failure {
            // The LLM session died right after connecting (bad key/model,
            // API outage, ...). Back off so we don't hammer the endpoint.
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(10));
        } else {
            // Config change, manual restart, or a session that had been
            // healthy and then dropped: rebuild immediately.
            backoff = Duration::from_secs(2);
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatchExit {
    Shutdown,
    Restart,
}

async fn watch(state: &Arc<AppState>, handle: &Arc<PipelineHandle>) -> WatchExit {
    let last_provider = state.config.read().llm.provider.clone();
    let last_api_key = state.config.read().llm.api_key.clone();
    let last_model = state.config.read().llm.model.clone();
    let last_endpoint = state.config.read().llm.endpoint.clone();
    let last_audio_mode = state.config.read().audio.mode.clone();
    let last_device = state.config.read().audio.device.clone();
    let mut last_audio_active = state.status.read().audio_active;
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    loop {
        tokio::select! {
            _ = handle.restart_notify.notified() => {
                return if *handle.shutdown_rx.borrow() {
                    WatchExit::Shutdown
                } else {
                    WatchExit::Restart
                };
            }
            _ = ticker.tick() => {}
        }
        if *handle.shutdown_rx.borrow() {
            return WatchExit::Shutdown;
        }
        if !handle.is_running() {
            return WatchExit::Restart;
        }
        let cur = state.config.read().clone();
        if cur.llm.provider != last_provider
            || cur.llm.api_key != last_api_key
            || cur.llm.model != last_model
            || cur.llm.endpoint != last_endpoint
            || cur.audio.mode != last_audio_mode
            || cur.audio.device != last_device
        {
            info!("config changed, restarting pipeline");
            return WatchExit::Restart;
        }
        // Detect audio stream disconnect (e.g. paused live stream) for the
        // cpal capture modes. In `obs_filter` mode `audio_active` only
        // mirrors whether the OBS plugin's TCP feed is attached: the ingest
        // listener and its sender registration survive a plugin reconnect,
        // so restarting the LLM session here would only drop buffered speech
        // and interrupt subtitles for no reason.
        if cur.audio.mode != "obs_filter" {
            let audio_active = state.status.read().audio_active;
            if last_audio_active && !audio_active {
                info!("audio stream disconnected, restarting pipeline to prepare for reconnection");
                return WatchExit::Restart;
            }
            last_audio_active = audio_active;
        }
    }
}

async fn try_start(state: &Arc<AppState>, handle: &Arc<PipelineHandle>) -> Result<()> {
    let cfg = state.config.read().clone();
    // The mock provider needs no credentials; require a key for real ones.
    if cfg.llm.api_key.is_empty() && cfg.llm.provider != "mock" {
        anyhow::bail!("API key not set; configure it in the admin panel first");
    }

    let (raw_tx, mut raw_rx) = mpsc::channel::<Vec<i16>>(PCM_CHANNEL_CAPACITY);
    let (speech_tx, speech_rx) = mpsc::channel::<Vec<i16>>(PCM_CHANNEL_CAPACITY);

    let use_obs_filter = cfg.audio.mode == "obs_filter";
    let mut capturer_slot: Option<AudioCapturer> = None;
    let mut ingest_guard: Option<crate::ingest::Registration> = None;
    if use_obs_filter {
        // Audio arrives over the local ingest TCP port from the OBS plugin
        // filter; no cpal capture needed.
        ingest_guard = Some(crate::ingest::register(raw_tx.clone()));
        info!(
            port = cfg.audio.ingest_port,
            "audio input: OBS filter ingest (waiting for the plugin to stream audio)"
        );
    } else {
        let capturer = AudioCapturer::new(cfg.audio.clone());
        capturer
            .start(raw_tx)
            .map_err(|e| anyhow::anyhow!("audio start failed: {e}"))?;
        capturer_slot = Some(capturer);
    }
    {
        let mut s = state.status.write();
        // In obs_filter mode audio only becomes active once the OBS plugin
        // connects to the ingest port; claiming true before that hid the
        // real state from the admin panel and from the watcher.
        s.audio_active = if use_obs_filter {
            crate::ingest::active_connections() > 0
        } else {
            true
        };
        s.last_error = None;
    }
    let sink = state.subtitle.sink();

    // VAD filter task.
    let vad_state = state.clone();
    let vad_cfg = cfg.filter.clone();
    let audio_task = tokio::spawn(async move {
        let mut vad = Vad::new(vad_cfg);
        let mut last_kind = SegmentKind::Silence;
        let mut silence_debounce_ms: u32 = 0;
        loop {
            let frame = match raw_rx.recv().await {
                Some(f) => f,
                None => {
                    info!("audio channel closed, marking audio inactive");
                    vad_state.status.write().audio_active = false;
                    return;
                }
            };
            let spec_rate = vad_state
                .config
                .read()
                .audio
                .sample_rate
                .max(16_000);
            let decision = vad.decide(&frame, spec_rate);
            match decision.kind {
                SegmentKind::Speech => {
                    let _ = speech_tx.try_send(frame.clone());
                    last_kind = SegmentKind::Speech;
                }
                SegmentKind::Music => {
                    last_kind = SegmentKind::Music;
                }
                SegmentKind::Silence => {
                    let _ = speech_tx.try_send(frame.clone());
                    if matches!(last_kind, SegmentKind::Speech) {
                        let frame_ms = (frame.len() as u64 * 1000
                            / spec_rate as u64) as u32;
                        silence_debounce_ms = silence_debounce_ms.saturating_add(frame_ms);
                        if silence_debounce_ms > 350 {
                            last_kind = SegmentKind::Silence;
                            silence_debounce_ms = 0;
                        }
                    } else {
                        last_kind = SegmentKind::Silence;
                    }
                }
            }
        }
    });

    // LLM task. Owns `speech_rx`.
    let llm_state = state.clone();
    let llm_handle = state.pipeline.clone();
    let alive = Arc::new(AtomicBool::new(true));
    let llm_alive = alive.clone();
    let llm_task = tokio::spawn(async move {
        let started = Instant::now();
        let provider = match crate::llm::build(&llm_state.config.read().llm) {
            Ok(p) => p,
            Err(e) => {
                if llm_alive.load(Ordering::SeqCst) {
                    let mut s = llm_state.status.write();
                    s.last_error = Some(format!("{e:#}"));
                    s.llm_connected = false;
                    drop(s);
                    // A provider that cannot even be built (e.g. bad model
                    // name) used to leave the pipeline "running" with a dead
                    // LLM task forever; ask the run-loop for a fresh attempt.
                    llm_handle.mark_llm_ended(true);
                }
                return;
            }
        };
        {
            let mut s = llm_state.status.write();
            s.llm_connected = true;
        }
        let outcome = provider.run(speech_rx, sink.clone()).await;
        match outcome {
            Ok(_) => {
                let mut s = llm_state.status.write();
                s.llm_connected = false;
            }
            Err(e) => {
                warn!(error = %e, "LLM session ended");
                let mut s = llm_state.status.write();
                s.llm_connected = false;
                s.last_error = Some(format!("{e:#}"));
            }
        }
        // If this pipeline generation is still alive, the realtime session
        // ended on its own (server close / network drop / provider error).
        // Nothing else would notice: subtitles would silently stop working
        // until the user manually clicked "重启管线". Trigger a rebuild.
        if llm_alive.load(Ordering::SeqCst) {
            let fast_failure = started.elapsed() < Duration::from_secs(15);
            llm_handle.mark_llm_ended(fast_failure);
        }
    });

    *handle.inner.lock() = Some(PipelineInner {
        _capturer: capturer_slot,
        _ingest_guard: ingest_guard,
        _llm_task: llm_task,
        _vad_task: tokio::spawn(async move {}), // legacy placeholder
        _audio_task: audio_task,
        alive,
    });

    Ok(())
}