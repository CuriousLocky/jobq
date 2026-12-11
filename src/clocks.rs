use crate::config::{pci_address, Config, AMDGPU};
use jobq::error;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const CPU: &str = "/sys/devices/system/cpu/cpufreq";

fn read(path: impl AsRef<Path>) -> io::Result<String> {
    let path = path.as_ref();
    Ok(fs::read_to_string(path)
        .map_err(|e| error(format!("{}: {e}", path.display())))?
        .trim()
        .to_owned())
}
fn write(path: impl AsRef<Path>, v: impl ToString) -> io::Result<()> {
    let path = path.as_ref();
    fs::write(path, format!("{}\n", v.to_string()))
        .map_err(|e| error(format!("{}: {e}", path.display())))
}
fn number(s: &str) -> io::Result<u64> {
    s.parse().map_err(|_| error(format!("bad number: {s}")))
}
fn bounds(p: &Path, low: u64, high: u64) -> io::Result<()> {
    let max = p.join("scaling_max_freq");
    let min = p.join("scaling_min_freq");
    if low > number(&read(&max)?)? {
        write(&max, high)?
    }
    write(&min, low)?;
    write(&max, high)?;
    verify_bounds(p, low, high)
}

fn verify_bounds(p: &Path, low: u64, high: u64) -> io::Result<()> {
    let min = p.join("scaling_min_freq");
    let max = p.join("scaling_max_freq");
    // cpufreq QoS updates can become visible after the sysfs write returns.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let actual = (number(&read(&min)?)?, number(&read(&max)?)?);
        if actual == (low, high) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(error(format!(
                "{}: requested {low}/{high} kHz, read {}/{} kHz",
                p.display(),
                actual.0,
                actual.1
            )));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn gpu_bounds(gpu: &Path) -> io::Result<(u64, u64)> {
    let text = read(gpu.join("pp_od_clk_voltage"))?.to_ascii_lowercase();
    let mut entries = text.lines().skip_while(|l| *l != "od_sclk:").skip(1);
    let mut next = || -> io::Result<u64> {
        number(
            entries
                .next()
                .and_then(|l| l.split_once(':'))
                .and_then(|(_, v)| v.trim().strip_suffix("mhz"))
                .map(str::trim)
                .ok_or_else(|| error("missing OD_SCLK"))?,
        )
    };
    Ok((next()?, next()?))
}
fn set_gpu(gpu: &Path, low: u64, high: u64) -> io::Result<()> {
    let path = gpu.join("pp_od_clk_voltage");
    for v in [format!("s 0 {low}"), format!("s 1 {high}"), "c".into()] {
        write(&path, v)?
    }
    if gpu_bounds(gpu)? != (low, high) {
        return Err(error("GPU bounds rejected"));
    }
    Ok(())
}
fn fclk_level(gpu: &Path, mhz: u32) -> io::Result<u64> {
    let table = read(gpu.join("pp_dpm_fclk"))?.to_ascii_lowercase();
    let target = format!("{mhz}mhz");
    for (level, value) in table.lines().filter_map(|s| s.split_once(':')) {
        if value.replace(' ', "").trim_end_matches('*') == target {
            return number(level.trim());
        }
    }
    Err(error(format!(
        "{mhz} MHz FCLK unavailable; check {}/pp_dpm_fclk",
        gpu.display()
    )))
}

pub struct Clocks {
    state: PathBuf,
    pub config: Config,
    cpu: PathBuf,
    driver: PathBuf,
    pub ready: Instant,
    #[cfg(test)]
    pub fake: bool,
}
impl Clocks {
    pub fn new(dir: &Path, config: Config) -> Self {
        Self {
            config,
            cpu: CPU.into(),
            driver: AMDGPU.into(),
            state: dir.join("clock-snapshot"),
            ready: Instant::now(),
            #[cfg(test)]
            fake: false,
        }
    }
    pub fn pinned(&self) -> bool {
        self.state.exists()
    }
    pub fn enabled(&self) -> bool {
        #[cfg(test)]
        if self.fake {
            return true;
        }
        self.config.cpu_mhz.is_some() || self.config.controls_gpu()
    }
    // Validate every requested control before changing any of them.
    pub fn plan(&self) -> io::Result<(String, Vec<PathBuf>)> {
        let cfg = &self.config;
        let mut original = String::from("v2\n");
        if cfg.controls_gpu() {
            let gpu = self.driver.join(&cfg.gpu_pci);
            if read(gpu.join("power_dpm_force_performance_level"))? != "auto" {
                return Err(error("amdgpu performance level must start in auto"));
            }
            original.push_str(&format!("gpu {}", cfg.gpu_pci));
            if let Some(mhz) = cfg.gpu_mhz {
                let (low, high) = gpu_bounds(&gpu)?;
                if !(low..=high).contains(&u64::from(mhz)) {
                    return Err(error(format!(
                        "GPU target {mhz} MHz outside {low}..{high} MHz"
                    )));
                }
                original.push_str(&format!(" {low} {high}"));
            }
            original.push('\n');
            if let Some(mhz) = cfg.fclk_mhz {
                fclk_level(&gpu, mhz)?;
            }
        }
        let mut policies = Vec::new();
        let Some(mhz) = cfg.cpu_mhz else {
            return Ok((original, policies));
        };
        for entry in fs::read_dir(&self.cpu)? {
            let e = entry?;
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("policy") {
                continue;
            }
            number(&name[6..])?;
            let min = number(&read(e.path().join("cpuinfo_min_freq"))?)?;
            let max = number(&read(e.path().join("cpuinfo_max_freq"))?)?;
            if !(min..=max).contains(&(u64::from(mhz) * 1000)) {
                return Err(error(format!(
                    "{name}: CPU target {mhz} MHz outside {min}..{max} kHz"
                )));
            }
            original.push_str(&format!(
                "{name} {} {}\n",
                number(&read(e.path().join("scaling_min_freq"))?)?,
                number(&read(e.path().join("scaling_max_freq"))?)?
            ));
            policies.push(e.path());
        }
        if policies.is_empty() {
            return Err(error("no CPU policies"));
        }
        Ok((original, policies))
    }
    pub fn pin(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fake {
            return fs::write(&self.state, "fake");
        }
        let (original, policies) = self.plan()?;
        let tmp = self.state.with_extension("tmp");
        fs::write(&tmp, original)?;
        fs::rename(tmp, &self.state)?;
        let khz = u64::from(self.config.cpu_mhz.unwrap_or_default()) * 1000;
        let apply = policies
            .iter()
            .try_for_each(|p| bounds(p, khz, khz))
            .and_then(|_| self.repin());
        if let Err(cause) = apply {
            return match self.restore() {
                Ok(()) => Err(cause),
                Err(rollback) => Err(error(format!(
                    "pin failed: {cause}; rollback failed: {rollback}"
                ))),
            };
        }
        Ok(())
    }
    pub fn repin(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fake {
            return Ok(());
        }
        let cfg = &self.config;
        if cfg.controls_gpu() {
            let gpu = self.driver.join(&cfg.gpu_pci);
            let level = cfg.fclk_mhz.map(|mhz| fclk_level(&gpu, mhz)).transpose()?;
            write(gpu.join("power_dpm_force_performance_level"), "manual")?;
            if let Some(mhz) = cfg.gpu_mhz {
                set_gpu(&gpu, mhz.into(), mhz.into())?;
            }
            if let Some(level) = level {
                write(gpu.join("pp_dpm_fclk"), level)?;
            }
        }
        self.ready = Instant::now() + Duration::from_secs(cfg.settle_seconds.into());
        Ok(())
    }
    pub fn restore(&mut self) -> io::Result<()> {
        if !self.pinned() {
            return Ok(());
        }
        #[cfg(test)]
        if self.fake {
            return fs::remove_file(&self.state);
        }
        let mut failures = Vec::new();
        let snapshot = read(&self.state)?;
        let mut rows = snapshot.lines();
        if rows.next() != Some("v2") || rows.clone().next().is_none() {
            return Err(error(
                "invalid or legacy clock snapshot; recover with the original jobqd",
            ));
        }
        for row in rows {
            let fields: Vec<_> = row.split_whitespace().collect();
            if let ["gpu", pci, rest @ ..] = fields.as_slice() {
                if !pci_address(pci) {
                    return Err(error("invalid snapshot PCI address"));
                }
                let gpu = self.driver.join(pci);
                let mode = gpu.join("power_dpm_force_performance_level");
                match rest {
                    [low, high] => {
                        let (low, high) = (number(low)?, number(high)?);
                        if gpu_bounds(&gpu).ok() != Some((low, high)) {
                            if let Err(e) =
                                write(&mode, "manual").and_then(|_| set_gpu(&gpu, low, high))
                            {
                                failures.push(e.to_string());
                            }
                        }
                    }
                    [] => (),
                    _ => return Err(error("invalid GPU snapshot")),
                }
                if read(&mode).as_deref().ok() != Some("auto") {
                    if let Err(e) = write(&mode, "auto") {
                        failures.push(e.to_string());
                    }
                }
                continue;
            }
            if fields.len() != 3
                || fields[0]
                    .strip_prefix("policy")
                    .is_none_or(|s| s.parse::<u32>().is_err())
            {
                return Err(error("invalid snapshot"));
            }
            if let Err(e) = bounds(
                &self.cpu.join(fields[0]),
                number(fields[1])?,
                number(fields[2])?,
            ) {
                failures.push(e.to_string())
            }
        }
        if !failures.is_empty() {
            return Err(error(failures.join("; ")));
        }
        fs::remove_file(&self.state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestDir;

    #[test]
    fn accepts_delayed_cpufreq_readback() {
        let dir = TestDir::new();
        let p = &dir.0;
        write(p.join("scaling_min_freq"), 3500000).unwrap();
        write(p.join("scaling_max_freq"), 5187500).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                write(p.join("next"), 3500000).unwrap();
                fs::rename(p.join("next"), p.join("scaling_max_freq")).unwrap();
            });
            verify_bounds(p, 3500000, 3500000).unwrap();
        });
    }

    fn fixture() -> (TestDir, Clocks) {
        let dir = TestDir::new();
        let mut clocks = Clocks::new(
            &dir.0,
            Config {
                gpu_pci: "0000:66:00.0".into(),
                ..Config::default()
            },
        );
        clocks.cpu = dir.0.join("cpu");
        clocks.driver = dir.0.join("amdgpu");
        (dir, clocks)
    }

    #[test]
    fn cpu_only_checks_range_and_restores_after_config_change() {
        let (_dir, mut c) = fixture();
        let policy = c.cpu.join("policy7");
        fs::create_dir_all(&policy).unwrap();
        for (file, value) in [
            ("cpuinfo_min_freq", 600000),
            ("cpuinfo_max_freq", 3289474),
            ("scaling_min_freq", 800000),
            ("scaling_max_freq", 3100000),
        ] {
            write(policy.join(file), value).unwrap();
        }
        c.config.cpu_mhz = Some(3500);
        assert!(c.pin().is_err());
        assert!(!c.pinned());
        c.config.cpu_mhz = Some(3000);
        c.pin().unwrap();
        verify_bounds(&policy, 3000000, 3000000).unwrap();
        c.config = Config::default();
        c.restore().unwrap();
        verify_bounds(&policy, 800000, 3100000).unwrap();
    }

    #[test]
    fn fclk_only_uses_advertised_index_and_restores_original_device() {
        let (_dir, mut c) = fixture();
        let gpu = c.driver.join(&c.config.gpu_pci);
        fs::create_dir_all(&gpu).unwrap();
        let mode = gpu.join("power_dpm_force_performance_level");
        write(&mode, "auto").unwrap();
        let table = gpu.join("pp_dpm_fclk");
        write(&table, "0: 400Mhz\n7: 1960Mhz *").unwrap();
        c.config.fclk_mhz = Some(2000);
        assert!(c.pin().is_err());
        assert_eq!(read(&mode).unwrap(), "auto");
        c.config.fclk_mhz = Some(1960);
        c.pin().unwrap();
        assert_eq!(read(&table).unwrap(), "7");
        assert_eq!(read(&mode).unwrap(), "manual");
        c.config = Config::default();
        c.restore().unwrap();
        assert_eq!(read(&mode).unwrap(), "auto");
    }

    #[test]
    fn gpu_snapshot_retains_nonstandard_bounds_on_failed_rollback() {
        let (_dir, mut c) = fixture();
        let gpu = c.driver.join(&c.config.gpu_pci);
        fs::create_dir_all(&gpu).unwrap();
        write(gpu.join("power_dpm_force_performance_level"), "auto").unwrap();
        let od = gpu.join("pp_od_clk_voltage");
        let original = "OD_SCLK:\n0: 400Mhz\n1: 2500Mhz";
        write(&od, original).unwrap();
        c.config.gpu_mhz = Some(2900);
        assert!(c.pin().is_err());
        assert!(!c.pinned());
        c.config.gpu_mhz = Some(2200);
        // A regular file cannot echo the committed OD table like the driver.
        assert!(c.pin().unwrap_err().to_string().contains("rollback failed"));
        assert!(read(&c.state)
            .unwrap()
            .contains("gpu 0000:66:00.0 400 2500"));
        write(&od, original).unwrap();
        c.restore().unwrap();
        assert!(!c.pinned());
    }
}
