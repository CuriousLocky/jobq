use jobq::error;
use std::{collections::HashSet, fs, io, path::Path};

pub const DEFAULT_PATH: &str = "/etc/jobqd.conf";
pub const AMDGPU: &str = "/sys/bus/pci/drivers/amdgpu";

pub struct Config {
    pub reserve_gib: u64,
    pub cpu_mhz: Option<u32>,
    pub gpu_mhz: Option<u32>,
    pub fclk_mhz: Option<u32>,
    pub settle_seconds: u32,
    pub gpu_pci: String,
    pub monitor_gpu: bool,
    pub clock_alert_percent: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            reserve_gib: 4,
            cpu_mhz: None,
            gpu_mhz: None,
            fclk_mhz: None,
            settle_seconds: 5,
            gpu_pci: "auto".into(),
            monitor_gpu: false,
            clock_alert_percent: 5,
        }
    }
}

pub fn pci_address(s: &str) -> bool {
    s.len() == 12
        && s.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b':',
            10 => b == b'.',
            11 => matches!(b, b'0'..=b'7'),
            _ => b.is_ascii_hexdigit(),
        })
}

impl Config {
    pub fn summary(&self) -> String {
        let freq = |v: Option<u32>| v.map_or_else(|| "off".into(), |n| n.to_string());
        format!("reserve_gib={} cpu_mhz={} gpu_mhz={} fclk_mhz={} settle_seconds={} gpu_pci={} monitor_gpu={} clock_alert_percent={}",
            self.reserve_gib, freq(self.cpu_mhz), freq(self.gpu_mhz), freq(self.fclk_mhz),
            self.settle_seconds, self.gpu_pci, self.monitor_gpu, self.clock_alert_percent)
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let text =
            fs::read_to_string(path).map_err(|e| error(format!("{}: {e}", path.display())))?;
        let mut cfg = Self::parse(&text)?;
        if cfg.monitor_gpu || cfg.controls_gpu() {
            cfg.resolve_gpu(Path::new(AMDGPU))?;
        }
        Ok(cfg)
    }

    fn parse(text: &str) -> io::Result<Self> {
        let mut cfg = Self::default();
        let mut seen = HashSet::new();
        for (i, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap().trim();
            if line.is_empty() {
                continue;
            }
            let invalid = || error(format!("invalid configuration at line {}: {line}", i + 1));
            let (k, v) = line.split_once('=').ok_or_else(invalid)?;
            let (k, v) = (k.trim(), v.trim());
            if !seen.insert(k) {
                return Err(error(format!("duplicate setting: {k}")));
            }
            let frequency = || match v {
                "off" => Ok(None),
                _ => v
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .map(Some)
                    .ok_or_else(invalid),
            };
            match k {
                "reserve_gib" => cfg.reserve_gib = v.parse().map_err(|_| invalid())?,
                "cpu_mhz" => cfg.cpu_mhz = frequency()?,
                "gpu_mhz" => cfg.gpu_mhz = frequency()?,
                "fclk_mhz" => cfg.fclk_mhz = frequency()?,
                "settle_seconds" => cfg.settle_seconds = v.parse().map_err(|_| invalid())?,
                "gpu_pci" if v == "auto" || pci_address(v) => cfg.gpu_pci = v.to_ascii_lowercase(),
                "monitor_gpu" => cfg.monitor_gpu = v.parse().map_err(|_| invalid())?,
                "clock_alert_percent" => {
                    cfg.clock_alert_percent =
                        v.parse().ok().filter(|n| *n < 100).ok_or_else(invalid)?
                }
                _ => return Err(invalid()),
            }
        }
        Ok(cfg)
    }

    pub fn controls_gpu(&self) -> bool {
        self.gpu_mhz.is_some() || self.fclk_mhz.is_some()
    }

    fn resolve_gpu(&mut self, driver: &Path) -> io::Result<()> {
        if self.gpu_pci == "auto" {
            let mut devices = Vec::new();
            for entry in
                fs::read_dir(driver).map_err(|e| error(format!("{}: {e}", driver.display())))?
            {
                let name = entry?.file_name().to_string_lossy().into_owned();
                if pci_address(&name) {
                    devices.push(name);
                }
            }
            if devices.len() != 1 {
                return Err(error(format!(
                    "set gpu_pci explicitly; found amdgpu devices: {devices:?}"
                )));
            }
            self.gpu_pci = devices.pop().unwrap();
        }
        if !driver.join(&self.gpu_pci).is_dir() {
            return Err(error(format!("{} is not bound to amdgpu", self.gpu_pci)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_settings() {
        for text in [
            "cpu_mhz=0",
            "gpu_pci=../foo",
            "gpu_mhz=off\ngpu_mhz=1",
            "fclk=123",
            "monitor_gpu=yes",
            "clock_alert_percent=100",
        ] {
            assert!(Config::parse(text).is_err());
        }
    }
    #[test]
    fn selects_only_unambiguous_devices() {
        let root = std::env::temp_dir().join(format!("jobq-driver-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("module")).unwrap();
        let mut cfg = Config::parse(include_str!("../profiles/hx370.conf")).unwrap();
        assert!(cfg.resolve_gpu(&root).is_err());
        fs::create_dir(root.join("0000:66:00.0")).unwrap();
        cfg.resolve_gpu(&root).unwrap();
        assert_eq!(cfg.gpu_pci, "0000:66:00.0");
        fs::create_dir(root.join("0000:01:00.0")).unwrap();
        cfg.resolve_gpu(&root).unwrap();
        assert!(Config::default().resolve_gpu(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
