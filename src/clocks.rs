use jobq::error;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const GPU: &str = "/sys/bus/pci/devices/0000:c5:00.0";
const CPU: &str = "/sys/devices/system/cpu/cpufreq";

fn read(path: impl AsRef<Path>) -> io::Result<String> {
    Ok(fs::read_to_string(path)?.trim().to_owned())
}
fn write(path: impl AsRef<Path>, v: impl ToString) -> io::Result<()> {
    fs::write(path, format!("{}\n", v.to_string()))
}
fn number(s: &str) -> io::Result<u64> {
    s.parse().map_err(|_| error(format!("bad number: {s}")))
}
fn gpu(file: &str) -> PathBuf {
    Path::new(GPU).join(file)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_delayed_cpufreq_readback() {
        let p = std::env::temp_dir().join(format!("jobq-policy-{}", std::process::id()));
        fs::create_dir(&p).unwrap();
        write(p.join("scaling_min_freq"), 3500000).unwrap();
        write(p.join("scaling_max_freq"), 5187500).unwrap();
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(30));
                write(p.join("next"), 3500000).unwrap();
                fs::rename(p.join("next"), p.join("scaling_max_freq")).unwrap();
            });
            verify_bounds(&p, 3500000, 3500000).unwrap();
        });
        fs::remove_dir_all(p).unwrap();
    }
}
fn gpu_bounds() -> io::Result<(u64, u64)> {
    let text = read(gpu("pp_od_clk_voltage"))?.to_ascii_lowercase();
    let mut entries = text.lines().skip_while(|l| *l != "od_sclk:").skip(1);
    let mut next = || -> io::Result<u64> {
        number(
            entries
                .next()
                .and_then(|l| l.split_once(':'))
                .and_then(|(_, v)| v.trim().strip_suffix("mhz"))
                .ok_or_else(|| error("missing OD_SCLK"))?,
        )
    };
    Ok((next()?, next()?))
}
fn set_gpu(low: u64, high: u64) -> io::Result<()> {
    let path = gpu("pp_od_clk_voltage");
    for v in [format!("s 0 {low}"), format!("s 1 {high}"), "c".into()] {
        write(&path, v)?
    }
    if gpu_bounds()? != (low, high) {
        return Err(error("GPU bounds rejected"));
    }
    Ok(())
}
pub struct Clocks {
    state: PathBuf,
    pub ready: Instant,
    #[cfg(test)]
    pub fake: bool,
}
impl Clocks {
    pub fn new(dir: &Path) -> Self {
        Self {
            state: dir.join("clock-snapshot"),
            ready: Instant::now(),
            #[cfg(test)]
            fake: false,
        }
    }
    pub fn pinned(&self) -> bool {
        self.state.exists()
    }
    pub fn pin(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fake {
            fs::write(&self.state, "fake")?;
            return Ok(());
        }
        if read(gpu("vendor"))? != "0x1002"
            || read(gpu("device"))? != "0x1586"
            || read(gpu("power_dpm_force_performance_level"))? != "auto"
            || gpu_bounds()? != (600, 2900)
        {
            return Err(error("expected stock AMD GPU policy"));
        }
        let mut original = String::new();
        let mut policies = Vec::new();
        for entry in fs::read_dir(CPU)? {
            let e = entry?;
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("policy") {
                continue;
            }
            number(&name[6..])?;
            original.push_str(&format!(
                "{name} {} {}\n",
                read(e.path().join("scaling_min_freq"))?,
                read(e.path().join("scaling_max_freq"))?
            ));
            policies.push(e.path());
        }
        if policies.is_empty() {
            return Err(error("no CPU policies"));
        }
        let tmp = self.state.with_extension("tmp");
        fs::write(&tmp, original)?;
        fs::rename(tmp, &self.state)?;
        let apply = policies
            .iter()
            .try_for_each(|p| bounds(p, 3500000, 3500000))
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
        let table = read(gpu("pp_dpm_fclk"))?.to_ascii_lowercase();
        let level = table
            .lines()
            .filter_map(|s| s.split_once(':'))
            .find(|(_, s)| s.split_whitespace().next() == Some("2000mhz"))
            .ok_or_else(|| error("2000 MHz FCLK unavailable"))?
            .0;
        write(gpu("power_dpm_force_performance_level"), "manual")?;
        set_gpu(2900, 2900)?;
        write(gpu("pp_dpm_fclk"), number(level)?)?;
        self.ready = Instant::now() + Duration::from_secs(5);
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
        let mode = gpu("power_dpm_force_performance_level");
        if read(&mode).as_deref().ok() != Some("auto") || gpu_bounds().ok() != Some((600, 2900)) {
            if let Err(e) = write(&mode, "manual").and_then(|_| set_gpu(600, 2900)) {
                failures.push(e.to_string())
            }
            if let Err(e) = write(&mode, "auto") {
                failures.push(e.to_string())
            }
        }
        for row in read(&self.state)?.lines() {
            let fields: Vec<_> = row.split_whitespace().collect();
            if fields.len() != 3
                || !fields[0]
                    .strip_prefix("policy")
                    .is_some_and(|s| s.parse::<u32>().is_ok())
            {
                return Err(error("invalid snapshot"));
            }
            if let Err(e) = bounds(
                &Path::new(CPU).join(fields[0]),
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
