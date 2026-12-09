//! Optional package-temperature backoff for the supervised writer.

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use semon_push::Stop;

use crate::sd_notify::Notifier;

pub(crate) struct Thermal {
    sensor: Option<PathBuf>,
    pause_c: i32,
    resume_c: i32,
}

impl Thermal {
    pub(crate) fn new(sensor: Option<&Path>, pause_c: i32, resume_c: i32) -> Self {
        let sensor = sensor.and_then(|path| {
            if path != Path::new("auto") {
                return Some(path.to_owned());
            }
            let found = discover_sensor(Path::new("/sys/class"));
            if found.is_none() {
                eprintln!("semon: no package thermal sensor found");
            }
            found
        });
        Self {
            sensor,
            pause_c,
            resume_c,
        }
    }

    /// Wait for a hot or unreadable sensor to cool. Returns whether this call
    /// entered a thermal pause.
    pub(crate) fn wait_if_hot(&self, stop: &Stop, notifier: &Notifier) -> bool {
        self.wait_if_hot_with_interval(stop, notifier, Duration::from_secs(5))
    }

    fn wait_if_hot_with_interval(
        &self,
        stop: &Stop,
        notifier: &Notifier,
        poll_interval: Duration,
    ) -> bool {
        let Some(sensor) = &self.sensor else {
            return false;
        };
        let mut paused = false;
        while !stop.is_stopped() {
            let temp = fs::read_to_string(sensor)
                .ok()
                .and_then(|value| value.trim().parse::<i64>().ok());
            if !must_pause(temp, paused, self.pause_c, self.resume_c) {
                return paused;
            }
            let status = match temp {
                Some(milli) => format!("thermal_paused temp={}C", milli / 1000),
                None => format!("thermal_paused cannot read {}", sensor.display()),
            };
            if !paused {
                eprintln!("semon: {status}");
                notifier.watchdog_force(&status);
                paused = true;
            } else {
                notifier.watchdog(&status);
            }
            if stop.sleep(poll_interval) {
                return paused;
            }
        }
        paused
    }
}

fn must_pause(temp: Option<i64>, paused: bool, pause_c: i32, resume_c: i32) -> bool {
    temp.is_none_or(|milli| {
        if paused {
            milli > i64::from(resume_c) * 1000
        } else {
            milli >= i64::from(pause_c) * 1000
        }
    })
}

fn entries(dir: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
}

fn discover_sensor(sys_class: &Path) -> Option<PathBuf> {
    for zone in entries(&sys_class.join("thermal")) {
        if zone
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("thermal_zone"))
            && fs::read_to_string(zone.join("type"))
                .is_ok_and(|value| value.trim() == "x86_pkg_temp")
        {
            let temp = zone.join("temp");
            if temp.is_file() {
                return Some(temp);
            }
        }
    }
    for hwmon in entries(&sys_class.join("hwmon")).filter(|path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("hwmon"))
    }) {
        for label in entries(&hwmon) {
            let Some(stem) = label
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix("_label"))
                .filter(|name| name.starts_with("temp"))
            else {
                continue;
            };
            if fs::read_to_string(&label)
                .is_ok_and(|value| matches!(value.trim(), "Package id 0" | "Tctl"))
            {
                let input = hwmon.join(format!("{stem}_input"));
                if input.is_file() {
                    return Some(input);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fails_closed_and_resumes_only_at_the_lower_threshold() {
        assert!(!must_pause(Some(74_999), false, 75, 65));
        assert!(must_pause(Some(75_000), false, 75, 65));
        assert!(must_pause(Some(70_000), true, 75, 65));
        assert!(must_pause(Some(65_001), true, 75, 65));
        assert!(!must_pause(Some(65_000), true, 75, 65));
        assert!(must_pause(None, false, 75, 65));
        assert!(must_pause(None, true, 75, 65));
    }

    #[test]
    fn finds_package_sensor_before_hwmon_fallback() {
        let sys = tempfile::tempdir().unwrap();
        let hwmon = sys.path().join("hwmon/hwmon0");
        fs::create_dir_all(&hwmon).unwrap();
        fs::write(hwmon.join("temp1_label"), "Tctl\n").unwrap();
        let fallback = hwmon.join("temp1_input");
        fs::write(&fallback, "66000\n").unwrap();
        assert_eq!(discover_sensor(sys.path()), Some(fallback));

        let zone = sys.path().join("thermal/thermal_zone1");
        fs::create_dir_all(&zone).unwrap();
        fs::write(zone.join("type"), "x86_pkg_temp\n").unwrap();
        let package = zone.join("temp");
        fs::write(&package, "75000\n").unwrap();
        assert_eq!(discover_sensor(sys.path()), Some(package));
    }

    #[test]
    fn wait_if_hot_reports_pause_and_cool_sensor() {
        let sensor_dir = tempfile::tempdir().unwrap();
        let sensor = sensor_dir.path().join("temp");
        fs::write(&sensor, "75000\n").unwrap();
        let thermal = Thermal::new(Some(&sensor), 75, 65);
        let stop = Stop::new();
        let stopped = Stop::new();
        stopped.stop();
        assert!(!thermal.wait_if_hot_with_interval(
            &stopped,
            &Notifier::new(),
            Duration::from_millis(1)
        ));
        let sensor_to_cool = sensor.clone();
        let cooling = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            fs::write(sensor_to_cool, "65000\n").unwrap();
        });

        assert!(thermal.wait_if_hot_with_interval(
            &stop,
            &Notifier::new(),
            Duration::from_millis(1)
        ));
        cooling.join().unwrap();
        assert!(!thermal.wait_if_hot(&stop, &Notifier::new()));
    }
}
