mod audio;
mod gigaam;
mod weights;

use super::{freehand_home, DesktopAppContext};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use tauri::{ipc::Channel, State, WebviewWindow};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Start,
    Install,
    Finish,
    Cancel,
    Devices,
    Unload,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VoiceOptions {
    device_id: String,
    idle_minutes: Option<u64>,
    silence_ms: u32,
}

impl VoiceOptions {
    fn idle(&self) -> Duration {
        Duration::from_secs(self.idle_minutes.unwrap_or(5).min(60) * 60)
    }
}

#[derive(Default)]
struct Job {
    id: u32,
    finish: AtomicBool,
    cancel: CancellationToken,
}

type Idle<T> = Arc<Mutex<Option<(Instant, T)>>>;

fn evict_idle<T>(cache: &Idle<T>, now: Instant) {
    // An earlier timer must not release a more recent recording's model.
    let retired = cache
        .lock()
        .unwrap()
        .take_if(|(deadline, _)| now >= *deadline);
    drop(retired);
}

#[derive(Default)]
pub struct Voice {
    current: Mutex<Option<Arc<Job>>>,
    cached: Idle<gigaam::Model>,
}

impl Voice {
    pub fn close(&self) {
        if let Some(job) = self.current.lock().unwrap().as_ref() {
            job.cancel.cancel();
        }
        self.cached.lock().unwrap().take();
    }

    fn begin(&self, id: u32) -> Result<Arc<Job>> {
        let mut current = self.current.lock().unwrap();
        ensure!(current.is_none(), "Voice input is still busy");
        let job = Arc::new(Job {
            id,
            ..Job::default()
        });
        *current = Some(job.clone());
        Ok(job)
    }

    fn stop(&self, id: u32, cancel: bool) {
        let current = self.current.lock().unwrap();
        if let Some(job) = current.as_ref().filter(|j| j.id == id) {
            if cancel {
                job.cancel.cancel();
            } else {
                job.finish.store(true, Ordering::Relaxed);
            }
        }
    }

    async fn run(
        &self,
        action: Action,
        id: u32,
        updates: Channel<Value>,
        options: VoiceOptions,
    ) -> Result<Value> {
        if matches!(action, Action::Devices) {
            return tokio::task::spawn_blocking(audio::input_devices).await?;
        }
        if matches!(action, Action::Unload) {
            let cached = self.cached.clone();
            tokio::task::spawn_blocking(move || {
                cached.lock().unwrap().take();
            })
            .await?;
            return Ok(Value::Null);
        }
        if matches!(action, Action::Finish | Action::Cancel) {
            self.stop(id, matches!(action, Action::Cancel));
            return Ok(Value::Null);
        }
        let job = self.begin(id)?;
        let result = execute(action, job, updates, self.cached.clone(), options).await;
        self.current.lock().unwrap().take();
        result
    }
}

async fn execute(
    action: Action,
    job: Arc<Job>,
    updates: Channel<Value>,
    cached: Idle<gigaam::Model>,
    options: VoiceOptions,
) -> Result<Value> {
    let dir = freehand_home().join("models/gigaam-v4-rnnt-stream-int8");
    if matches!(action, Action::Install) {
        cached.lock().unwrap().take();
        tokio::select! {
            _ = job.cancel.cancelled() => return Ok(Value::Null),
            result = weights::install(&dir, |percent| Ok(updates.send(json!({"percent": percent}))?)) => {
                result.context("Could not install GigaAM. Check your connection and free space")?;
                return Ok(json!({"installed": true}));
            }
        }
    }
    tokio::task::spawn_blocking(move || {
        if job.cancel.is_cancelled() {
            return Ok(Value::Null);
        }
        let idle = options.idle();
        let warm = cached
            .lock()
            .unwrap()
            .take()
            .filter(|(deadline, _)| !idle.is_zero() && Instant::now() < *deadline);
        let mut model = match warm {
            Some((_, model)) => model,
            None => {
                if !weights::installed(&dir) {
                    return Ok(json!({"missing": true}));
                }
                gigaam::Model::load(&dir)
                    .map_err(|err| anyhow::anyhow!("Could not load GigaAM: {err:#}"))?
            }
        };
        if job.cancel.is_cancelled() {
            return Ok(Value::Null);
        }
        let result = audio::listen(model.start()?, &job, updates, &options)?;
        if idle.is_zero() {
            return Ok(result);
        }
        {
            let mut slot = cached.lock().unwrap();
            if job.cancel.is_cancelled() {
                return Ok(Value::Null);
            }
            *slot = Some((Instant::now() + idle, model));
        }
        let weak = Arc::downgrade(&cached);
        tokio::spawn(async move {
            tokio::time::sleep(idle).await;
            if let Some(cache) = weak.upgrade() {
                tokio::task::spawn_blocking(move || evict_idle(&cache, Instant::now()));
            }
        });
        Ok(result)
    })
    .await?
}

#[tauri::command]
pub async fn desktop_voice(
    window: WebviewWindow,
    ctx: State<'_, DesktopAppContext>,
    voice: State<'_, Voice>,
    action: Action,
    id: u32,
    updates: Channel<Value>,
    options: Option<VoiceOptions>,
) -> Result<Value, String> {
    if window.label() != "main"
        || !window
            .url()
            .is_ok_and(|url| url.origin() == ctx.boot_url.origin())
    {
        return Err("Voice input is only available in the main window".into());
    }
    voice
        .run(action, id, updates, options.unwrap_or_default())
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_eviction_never_drops_an_active_or_refreshed_model() {
        let now = Instant::now();
        let idle = VoiceOptions::default().idle();
        let cache = Arc::new(Mutex::new(Some((now + idle, 7))));
        let (_, active) = cache.lock().unwrap().take().unwrap();
        evict_idle(&cache, now + idle);
        *cache.lock().unwrap() = Some((now + idle * 2, active));
        evict_idle(&cache, now + idle + Duration::from_secs(1));
        assert_eq!(cache.lock().unwrap().unwrap().1, 7);
        evict_idle(&cache, now + idle * 2);
        assert!(cache.lock().unwrap().is_none());
    }

    #[test]
    fn idle_options_allow_unloading_and_bound_retention() {
        for (requested, seconds) in [
            (None, 300),
            (Some(0), 0),
            (Some(2), 120),
            (Some(u64::MAX), 3600),
        ] {
            let options: VoiceOptions =
                serde_json::from_value(json!({"idleMinutes":requested})).unwrap();
            assert_eq!(options.idle().as_secs(), seconds);
        }
    }

    #[test]
    fn only_the_current_recording_can_be_stopped() {
        let voice = Voice::default();
        let job = voice.begin(7).unwrap();
        assert!(voice.begin(8).is_err());
        voice.stop(6, true);
        assert!(!job.cancel.is_cancelled());
        voice.stop(7, false);
        assert!(job.finish.load(Ordering::Relaxed));
        assert!(!job.cancel.is_cancelled());
        voice.close();
        assert!(job.cancel.is_cancelled());
    }
}
