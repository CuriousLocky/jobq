use crate::config::{Config, AMDGPU};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_secs(1);
const SAMPLES: u8 = 3;

// None means idle, Err means telemetry was unavailable, not a 0 MHz reading.
type Reading = Result<Option<u32>, ()>;

#[derive(Default)]
struct Alert {
    low: u8,
    missing: u8,
    warned: bool,
    unavailable: bool,
}

impl Alert {
    fn observe(
        &mut self,
        name: &str,
        target: u32,
        tolerance: u8,
        value: Reading,
    ) -> Option<String> {
        let low = matches!(value, Ok(Some(mhz)) if u64::from(mhz)*100 < u64::from(target)*u64::from(100-tolerance));
        self.low = if low { self.low.saturating_add(1) } else { 0 };
        self.missing = if value.is_err() {
            self.missing.saturating_add(1)
        } else {
            0
        };
        if self.missing == SAMPLES && !self.unavailable {
            self.unavailable = true;
            return Some(format!(
                "{name} frequency telemetry unavailable; cannot verify {target} MHz"
            ));
        }
        if self.low == SAMPLES && !self.warned {
            self.warned = true;
            let mhz = value.ok()??;
            return Some(format!("{name} below target for {SAMPLES} consecutive samples: {mhz} MHz now, target {target} MHz (tolerance {tolerance}%)"));
        }
        None
    }
}

type CpuTimes = BTreeMap<u32, (u64, u64)>;

fn cpu_times() -> Option<CpuTimes> {
    let text = fs::read_to_string("/proc/stat").ok()?;
    let mut times = CpuTimes::new();
    for line in text
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with("cpu"))
    {
        let mut fields = line.split_whitespace();
        let id = fields.next()?.strip_prefix("cpu")?.parse().ok()?;
        // Guest time is already counted in user/nice.
        let ticks = fields
            .take(8)
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
            .ok()?;
        let total = ticks.iter().sum::<u64>();
        times.insert(id, (total, total - ticks.get(3)? - ticks.get(4)?));
    }
    (!times.is_empty()).then_some(times)
}

fn number(path: impl AsRef<Path>) -> Option<u32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

fn busy_cpu(previous: &CpuTimes, current: &CpuTimes, read: impl Fn(u32) -> Option<u32>) -> Reading {
    let mut slowest = None;
    for (&id, &(total, busy)) in current {
        let Some(&(old_total, old_busy)) = previous.get(&id) else {
            continue;
        };
        let elapsed = total.saturating_sub(old_total);
        if elapsed == 0 || busy.saturating_sub(old_busy) * 2 < elapsed {
            continue;
        }
        let mhz = read(id).ok_or(())? / 1000;
        slowest = Some(slowest.map_or(mhz, |min: u32| min.min(mhz)));
    }
    Ok(slowest)
}

fn gpu_sensor(gpu: &Path) -> Option<PathBuf> {
    fs::read_dir(gpu.join("hwmon"))
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|dir| fs::read_to_string(dir.join("freq1_label")).is_ok_and(|s| s.trim() == "sclk"))
        .map(|dir| dir.join("freq1_input"))
}

// Linux kgd_pp_interface.h: gpu_metrics_v3_0.average_fclk_frequency.
// The selected pp_dpm_fclk level alone is not evidence of actual frequency.
fn fclk(metrics: &[u8]) -> Reading {
    if metrics.get(..4) != Some(&[8, 1, 3, 0]) || metrics.len() != 264 {
        return Err(());
    }
    match u16::from_le_bytes([metrics[182], metrics[183]]) {
        u16::MAX => Err(()),
        mhz => Ok(Some(mhz.into())),
    }
}

pub struct Monitor {
    pub next: Instant,
    previous: Option<CpuTimes>,
    gpu_sensor: Option<PathBuf>,
    cpu: Alert,
    gpu: Alert,
    fabric: Alert,
}

impl Monitor {
    pub fn new(cfg: &Config) -> Option<Self> {
        if cfg.clock_alert_percent == 0 || (cfg.cpu_mhz.is_none() && !cfg.controls_gpu()) {
            return None;
        }
        Some(Self {
            next: Instant::now() + INTERVAL,
            previous: cfg.cpu_mhz.and_then(|_| cpu_times()),
            gpu_sensor: cfg
                .gpu_mhz
                .and_then(|_| gpu_sensor(&Path::new(AMDGPU).join(&cfg.gpu_pci))),
            cpu: Alert::default(),
            gpu: Alert::default(),
            fabric: Alert::default(),
        })
    }

    pub fn sample(&mut self, cfg: &Config) -> Vec<String> {
        self.next = Instant::now() + INTERVAL;
        let mut warnings = Vec::new();
        let tolerance = cfg.clock_alert_percent;
        if let Some(target) = cfg.cpu_mhz {
            let current = cpu_times();
            let reading = match (&self.previous, &current) {
                (Some(old), Some(new)) => busy_cpu(old, new, |id| {
                    number(format!(
                        "/sys/devices/system/cpu/cpu{id}/cpufreq/cpuinfo_avg_freq"
                    ))
                }),
                _ => Err(()),
            };
            self.previous = current;
            warnings.extend(
                self.cpu
                    .observe("slowest busy CPU", target, tolerance, reading),
            );
        }
        let gpu = Path::new(AMDGPU).join(&cfg.gpu_pci);
        if let Some(target) = cfg.gpu_mhz {
            let reading = match number(gpu.join("gpu_busy_percent")) {
                Some(0..=9) => Ok(None),
                Some(_) => self
                    .gpu_sensor
                    .as_ref()
                    .and_then(number)
                    .map(|hz| Some(hz / 1_000_000))
                    .ok_or(()),
                None => Err(()),
            };
            warnings.extend(self.gpu.observe("GPU", target, tolerance, reading));
        }
        if let Some(target) = cfg.fclk_mhz {
            let reading = fs::read(gpu.join("gpu_metrics"))
                .map_err(|_| ())
                .and_then(|b| fclk(&b));
            warnings.extend(self.fabric.observe("FCLK", target, tolerance, reading));
        }
        warnings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_idle_cores_and_transient_dips() {
        let old = CpuTimes::from([(0, (100, 10)), (1, (100, 50))]);
        let new = CpuTimes::from([(0, (200, 11)), (1, (200, 150))]);
        let reading = busy_cpu(&old, &new, |id| (id == 1).then_some(604000));
        assert_eq!(reading, Ok(Some(604)));
        let mut alert = Alert::default();
        for value in [
            reading,
            reading,
            Ok(None),
            reading,
            Ok(Some(2850)),
            reading,
            reading,
        ] {
            assert!(alert.observe("CPU", 3000, 5, value).is_none());
        }
        assert!(alert
            .observe("CPU", 3000, 5, reading)
            .unwrap()
            .contains("604 MHz"));
        for _ in 0..5 {
            assert!(alert.observe("CPU", 3000, 5, reading).is_none());
        }
    }

    #[test]
    fn refuses_unknown_metrics_layout() {
        let mut bytes = [0; 264];
        bytes[..4].copy_from_slice(&[8, 1, 3, 0]);
        bytes[182..184].copy_from_slice(&1960u16.to_le_bytes());
        assert_eq!(fclk(&bytes), Ok(Some(1960)));
        bytes[3] = 1;
        assert!(fclk(&bytes).is_err());
        let mut alert = Alert::default();
        for _ in 0..2 {
            assert!(alert.observe("FCLK", 1960, 5, Err(())).is_none());
        }
        assert!(alert
            .observe("FCLK", 1960, 5, Err(()))
            .unwrap()
            .contains("unavailable"));
    }
}
