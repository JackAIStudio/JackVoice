//! Choose a channel once per take. System sampling never sits on the microphone path.
use super::Mode;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod macos;

const GPU_BUSY: u8 = 80;
const CPU_BUSY: u8 = 90;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const STALE: Duration = Duration::from_secs(3);
const RETRY_AFTER: Duration = Duration::from_secs(60);

/// Remember the preference across forced modes. Older settings keep local-first routing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoPreference {
    #[default]
    Local,
    Cloud,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Local,
    Cloud,
    RecordOnly,
}

/// Persist only the reason for automatic selection, never raw resource samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AutoReason {
    LocalPreferred,
    CloudPreferred,
    NoModel,
    NoKey,
    Offline,
    RecentCloudFailure,
    MemoryPressure,
    GpuBusy,
    CpuBusy,
    CloudInterrupted,
    ConnectTimeout,
    ConnectFailed,
    StreamStalled,
    StreamBacklog,
    FinishTimeout,
    FinishFailed,
    EmptyCloudResult,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub route: Route,
    pub reason: Option<AutoReason>,
}

impl Plan {
    pub fn phase(self) -> &'static str {
        match self.route {
            Route::Local => "local",
            Route::Cloud => "connecting",
            Route::RecordOnly => "unavailable",
        }
    }

    pub fn offloaded(self) -> bool {
        matches!(
            self.reason,
            Some(AutoReason::GpuBusy | AutoReason::CpuBusy | AutoReason::MemoryPressure)
        )
    }
}

#[derive(Default, Clone, Copy, Debug)]
struct Sample {
    cpu: Option<u8>,
    gpu: Option<u8>,
    pressure: bool,
}

#[derive(Default)]
struct Window {
    readings: VecDeque<Sample>,
    updated: Option<SystemTime>,
}

impl Window {
    // Wall time also advances while the Mac is asleep. Discard a pre-sleep burst.
    fn fresh(&self, now: SystemTime) -> bool {
        self.updated
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age < STALE)
    }

    fn add(&mut self, sample: Sample, now: SystemTime) {
        if !self.fresh(now) {
            self.readings.clear();
        }
        if self.readings.len() == 4 {
            self.readings.pop_front();
        }
        self.readings.push_back(sample);
        self.updated = Some(now);
    }

    fn pressure(&self, now: SystemTime) -> Option<AutoReason> {
        if !self.fresh(now) {
            return None;
        }
        let current = self.readings.back()?;
        if current.pressure {
            return Some(AutoReason::MemoryPressure);
        }
        // Require three separate high samples, including the latest one. Never
        // turn missing telemetry or a short inference burst into an upload.
        let sustained = |metric: fn(&Sample) -> Option<u8>, threshold| {
            let high = |sample: &Sample| metric(sample).is_some_and(|n| n >= threshold);
            high(current) && self.readings.iter().filter(|s| high(s)).count() >= 3
        };
        if sustained(|s| s.gpu, GPU_BUSY) {
            return Some(AutoReason::GpuBusy);
        }
        if sustained(|s| s.cpu, CPU_BUSY) {
            return Some(AutoReason::CpuBusy);
        }
        None
    }
}

struct Monitor {
    window: Arc<Mutex<Window>>,
    task: tauri::async_runtime::JoinHandle<()>,
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Monitor {
    fn start() -> Self {
        let window = Arc::new(Mutex::new(Window::default()));
        let readings = window.clone();
        let task = tauri::async_runtime::spawn(async move {
            let mut previous = None;
            loop {
                let Ok((sample, ticks)) =
                    tokio::task::spawn_blocking(move || sample_load(previous)).await
                else {
                    break;
                };
                readings.lock().add(sample, SystemTime::now());
                previous = ticks;
                // No burst of catch-up polls on wake.
                tokio::time::sleep(SAMPLE_INTERVAL).await;
            }
        });
        Self { window, task }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use macos::sample_load;
#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn sample_load(_: Option<[u32; 4]>) -> (Sample, Option<[u32; 4]>) {
    (Sample::default(), None)
}

#[derive(Default)]
pub struct Router {
    monitor: Mutex<Option<Monitor>>,
    failed_at: Mutex<Option<Instant>>,
}

impl Router {
    pub fn configure(
        &self,
        mode: Mode,
        preference: AutoPreference,
        has_key: bool,
        installed: bool,
    ) {
        let mut monitor = self.monitor.lock();
        if mode == Mode::Auto && preference == AutoPreference::Local && has_key && installed {
            monitor.get_or_insert_with(Monitor::start);
        } else {
            monitor.take();
        }
    }

    pub fn cloud_outcome(&self, success: bool) {
        *self.failed_at.lock() = (!success).then(Instant::now);
    }

    pub fn plan(
        &self,
        mode: Mode,
        preference: AutoPreference,
        has_key: bool,
        installed: bool,
    ) -> Plan {
        let pressure = self
            .monitor
            .lock()
            .as_ref()
            .and_then(|m| m.window.lock().pressure(SystemTime::now()));
        let recent_failure = self
            .failed_at
            .lock()
            .is_some_and(|t| t.elapsed() < RETRY_AFTER);
        choose(
            mode,
            preference,
            has_key,
            installed,
            pressure,
            recent_failure,
            super::offline,
        )
    }
}

fn choose(
    mode: Mode,
    preference: AutoPreference,
    has_key: bool,
    installed: bool,
    pressure: Option<AutoReason>,
    recent_failure: bool,
    offline: impl FnOnce() -> bool,
) -> Plan {
    use AutoReason::*;
    use Route::*;
    let (route, reason) = match mode {
        Mode::Local => (if installed { Local } else { RecordOnly }, None),
        Mode::Cloud => (if has_key { Cloud } else { RecordOnly }, None),
        Mode::Auto if !has_key => (if installed { Local } else { RecordOnly }, Some(NoKey)),
        // Only defer optional offloading. A cloud-first user gets a fresh
        // attempt on every online take, even after a previous interruption.
        Mode::Auto if installed && preference == AutoPreference::Local && recent_failure => {
            (Local, Some(RecentCloudFailure))
        }
        // Don't even query the network stack if we are going to stay on device.
        Mode::Auto if installed && preference == AutoPreference::Local && pressure.is_none() => {
            (Local, Some(LocalPreferred))
        }
        Mode::Auto if offline() => (if installed { Local } else { RecordOnly }, Some(Offline)),
        Mode::Auto if !installed => (Cloud, Some(NoModel)),
        Mode::Auto if preference == AutoPreference::Cloud => (Cloud, Some(CloudPreferred)),
        Mode::Auto => match pressure {
            Some(reason @ (MemoryPressure | GpuBusy | CpuBusy)) => (Cloud, Some(reason)),
            _ => (Local, Some(LocalPreferred)),
        },
    };
    Plan { route, reason }
}

#[cfg(test)]
mod tests {
    use super::*;
    use AutoReason::*;
    use Route::*;

    fn pressure(readings: &[(u8, u8)]) -> Option<AutoReason> {
        let mut window = Window::default();
        let mut t = SystemTime::UNIX_EPOCH;
        for &(gpu, cpu) in readings {
            t += SAMPLE_INTERVAL;
            window.add(
                Sample {
                    gpu: Some(gpu),
                    cpu: Some(cpu),
                    pressure: false,
                },
                t,
            );
        }
        window.pressure(t)
    }

    #[test]
    fn spikes_and_mixed_resources_never_count_as_sustained_pressure() {
        assert_eq!(pressure(&[]), None);
        assert_eq!(pressure(&[(100, 100); 2]), None);
        assert_eq!(pressure(&[(100, 0), (0, 100), (100, 0), (0, 100)]), None);
        assert_eq!(pressure(&[(79, 89); 9]), None);
        assert_eq!(
            pressure(&[(80, 0), (79, 10), (80, 0), (95, 40)]),
            Some(GpuBusy)
        );
        assert_eq!(pressure(&[(0, 90); 3]), Some(CpuBusy));
        assert_eq!(pressure(&[(100, 0), (100, 0), (100, 0), (25, 1)]), None);
        assert_eq!(
            pressure(&[(100, 0), (100, 0), (5, 0), (30, 0), (100, 0)]),
            None
        );
    }

    #[test]
    fn memory_pressure_is_immediate_and_stale_or_missing_data_is_local() {
        let mut w = Window::default();
        let t = SystemTime::now();
        w.add(
            Sample {
                pressure: true,
                ..Default::default()
            },
            t,
        );
        assert_eq!(w.pressure(t), Some(MemoryPressure));
        assert_eq!(w.pressure(t + STALE), None);
        assert_eq!(w.pressure(t - SAMPLE_INTERVAL), None);
        for i in 0..3 {
            w.add(
                Sample {
                    gpu: Some(96),
                    ..Default::default()
                },
                t + SAMPLE_INTERVAL * i,
            );
        }
        assert_eq!(w.pressure(t + SAMPLE_INTERVAL * 2), Some(GpuBusy));
        w.add(Sample::default(), t + SAMPLE_INTERVAL * 3);
        assert_eq!(w.pressure(t + SAMPLE_INTERVAL * 3), None);
        w.add(
            Sample {
                gpu: Some(99),
                ..Default::default()
            },
            t + Duration::from_secs(12),
        );
        assert_eq!(w.readings.len(), 1);
        assert_eq!(w.pressure(t + Duration::from_secs(12)), None);
    }

    #[test]
    fn forced_modes_and_missing_keys_never_probe_or_change_channels() {
        for preference in [AutoPreference::Local, AutoPreference::Cloud] {
            for busy in [None, Some(MemoryPressure), Some(GpuBusy), Some(CpuBusy)] {
                for key in [false, true] {
                    for model in [false, true] {
                        let never = || panic!("unnecessary reachability probe");
                        let local = choose(Mode::Local, preference, key, model, busy, false, never);
                        assert_eq!(local.route, if model { Local } else { RecordOnly });
                        assert_eq!(local.reason, None);
                        let cloud = choose(Mode::Cloud, preference, key, model, busy, true, never);
                        assert_eq!(cloud.route, if key { Cloud } else { RecordOnly });
                        assert_eq!(cloud.reason, None);
                        if !key {
                            let auto =
                                choose(Mode::Auto, preference, key, model, busy, false, never);
                            assert_eq!(auto.route, if model { Local } else { RecordOnly });
                            assert_eq!(auto.reason, Some(NoKey));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn auto_prefers_local_but_can_offload_only_before_capture() {
        let pref = AutoPreference::Local;
        let first = choose(Mode::Auto, pref, true, true, None, false, || panic!());
        assert_eq!(
            first,
            Plan {
                route: Local,
                reason: Some(LocalPreferred)
            }
        );
        assert_eq!(first.phase(), "local");
        for reason in [GpuBusy, CpuBusy, MemoryPressure] {
            let next = choose(Mode::Auto, pref, true, true, Some(reason), false, || false);
            assert_eq!(
                next,
                Plan {
                    route: Cloud,
                    reason: Some(reason)
                }
            );
            assert_eq!(next.phase(), "connecting");
            assert!(next.offloaded());
            let offline = choose(Mode::Auto, pref, true, true, Some(reason), false, || true);
            assert_eq!(
                offline,
                Plan {
                    route: Local,
                    reason: Some(Offline)
                }
            );
            assert!(!offline.offloaded());
            let bad = choose(
                Mode::Auto,
                pref,
                true,
                true,
                Some(reason),
                true,
                || panic!(),
            );
            assert_eq!(
                bad,
                Plan {
                    route: Local,
                    reason: Some(RecentCloudFailure)
                }
            );
        }
        assert_eq!(first.route, Local);
    }

    #[test]
    fn cloud_first_uses_doubao_even_when_idle_and_keeps_local_standby() {
        let pref = AutoPreference::Cloud;
        for busy in [None, Some(MemoryPressure), Some(GpuBusy), Some(CpuBusy)] {
            let online = choose(Mode::Auto, pref, true, true, busy, false, || false);
            assert_eq!(online.route, Cloud);
            assert_eq!(online.reason, Some(CloudPreferred));
            assert!(!online.offloaded());
            assert_eq!(online.phase(), "connecting");

            let offline = choose(Mode::Auto, pref, true, true, busy, false, || true);
            assert_eq!(offline.route, Local);
            assert_eq!(offline.reason, Some(Offline));
            let retry = choose(Mode::Auto, pref, true, true, busy, true, || false);
            assert_eq!(retry, online);
            assert_eq!(
                choose(Mode::Auto, pref, true, true, busy, true, || true),
                offline
            );
        }
    }

    #[test]
    fn missing_model_and_network_preserve_the_recording() {
        for preference in [AutoPreference::Local, AutoPreference::Cloud] {
            let no_net = choose(Mode::Auto, preference, true, false, None, false, || true);
            assert_eq!(
                no_net,
                Plan {
                    route: RecordOnly,
                    reason: Some(Offline)
                }
            );
            assert_eq!(no_net.phase(), "unavailable");
            let no_model = choose(Mode::Auto, preference, true, false, None, true, || false);
            assert_eq!(
                no_model,
                Plan {
                    route: Cloud,
                    reason: Some(NoModel)
                }
            );
            assert!(!no_model.offloaded());
        }
    }

    #[test]
    fn cloud_recovery_bypasses_cooldown_and_timer_expires() {
        let router = Router::default();
        router.cloud_outcome(false);
        assert_eq!(
            router
                .plan(Mode::Auto, AutoPreference::Local, true, true)
                .reason,
            Some(RecentCloudFailure)
        );
        router.cloud_outcome(true);
        assert!(router.failed_at.lock().is_none());
        *router.failed_at.lock() = Some(Instant::now() - RETRY_AFTER);
        assert_ne!(
            router
                .plan(Mode::Auto, AutoPreference::Local, true, true)
                .reason,
            Some(RecentCloudFailure)
        );
    }

    #[test]
    fn monitoring_only_runs_with_two_configured_channels_and_local_preference() {
        let router = Router::default();
        router.configure(Mode::Auto, AutoPreference::Local, true, false);
        assert!(router.monitor.lock().is_none());
        router.configure(Mode::Auto, AutoPreference::Local, false, true);
        assert!(router.monitor.lock().is_none());
        for (mode, preference) in [
            (Mode::Local, AutoPreference::Local),
            (Mode::Cloud, AutoPreference::Local),
            (Mode::Auto, AutoPreference::Cloud),
        ] {
            router.configure(Mode::Auto, AutoPreference::Local, true, true);
            let window = router.monitor.lock().as_ref().unwrap().window.clone();
            router.configure(Mode::Auto, AutoPreference::Local, true, true);
            assert!(Arc::ptr_eq(
                &window,
                &router.monitor.lock().as_ref().unwrap().window
            ));
            router.configure(mode, preference, true, true);
            assert!(router.monitor.lock().is_none());
        }
    }
}
