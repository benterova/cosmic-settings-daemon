// SPDX-License-Identifier: GPL-3.0-only

//! Night light: warms the display on a schedule.
//!
//! Reads the `NightLight` config written by COSMIC Settings, decides whether night
//! light should be active now, and fades the outputs' gamma toward the configured
//! color temperature through the gamma-control thread in [`gamma`].

mod color;
mod gamma;

use std::time::Duration;

use chrono::{Local, NaiveDateTime, NaiveTime, TimeDelta};
use cosmic_config::CosmicConfigEntry;
use cosmic_settings_daemon_config::{NightLight, NightLightSchedule};
use futures::StreamExt;
use geonames::GeoPosition;
use tokio::time::Instant;

use crate::sun::SunriseSunset;
use color::NEUTRAL_TEMPERATURE;

/// Duration of a fade between temperatures.
const FADE_DURATION: Duration = Duration::from_secs(2);
/// Number of gamma updates in a fade. Each update is a blocking modeset ioctl in the
/// compositor, so keep this small.
const FADE_STEPS: u32 = 20;
/// Longest time between schedule checks, as a safety net for missed timers.
const MAX_SLEEP: Duration = Duration::from_secs(10 * 60);

/// Whether a custom schedule from `start` to `end` covers `now`. The span wraps past
/// midnight when `start` is later than `end`. An empty span (`start == end`) never
/// covers any time.
pub fn custom_active(now: NaiveTime, start: NaiveTime, end: NaiveTime) -> bool {
    if start <= end {
        now >= start && now < end
    } else {
        now >= start || now < end
    }
}

/// The next time strictly after `now` that the clock reads `at`.
fn next_occurrence(now: NaiveDateTime, at: NaiveTime) -> NaiveDateTime {
    let today = now.date().and_time(at);
    if today > now {
        today
    } else {
        today + TimeDelta::days(1)
    }
}

/// The next start or end of a custom schedule after `now`.
pub fn next_custom_transition(
    now: NaiveDateTime,
    start: NaiveTime,
    end: NaiveTime,
) -> NaiveDateTime {
    next_occurrence(now, start).min(next_occurrence(now, end))
}

fn clock_time((hour, minute): (u8, u8)) -> NaiveTime {
    NaiveTime::from_hms_opt(u32::from(hour.min(23)), u32::from(minute.min(59)), 0)
        .unwrap_or(NaiveTime::MIN)
}

/// Whether night light should be active now, and when that may next change.
fn evaluate(config: &NightLight, sun: Option<&mut SunriseSunset>) -> (bool, Option<Instant>) {
    if !config.enabled {
        return (false, None);
    }

    match config.schedule {
        NightLightSchedule::AlwaysOn => (true, None),
        NightLightSchedule::Custom { start, end } => {
            let (start, end) = (clock_time(start), clock_time(end));
            let now = Local::now().naive_local();
            let active = custom_active(now.time(), start, end);
            let wait = (next_custom_transition(now, start, end) - now)
                .to_std()
                .unwrap_or(Duration::ZERO);
            (active, Some(Instant::now() + wait))
        }
        NightLightSchedule::SunsetToSunrise => {
            let Some(sun) = sun else {
                // No location yet. Stay off until the timezone is known.
                return (false, None);
            };
            let next = match sun.update_next() {
                Ok(next) => Some(next),
                Err(err) => {
                    log::error!("Failed to calculate the next sunrise or sunset: {err:?}");
                    None
                }
            };
            let active = sun.is_dark().unwrap_or(false);
            (active, next)
        }
    }
}

fn load_config() -> NightLight {
    match NightLight::config() {
        Ok(config) => match NightLight::get_entry(&config) {
            Ok(entry) => entry,
            Err((errs, entry)) => {
                for err in errs.into_iter().filter(cosmic_config::Error::is_err) {
                    log::error!("Failed to read the night light config: {err}");
                }
                entry
            }
        },
        Err(err) => {
            log::error!("Failed to open the night light config: {err}");
            NightLight::default()
        }
    }
}

/// A fade from one temperature to another, in fixed steps.
struct Fade {
    from: f64,
    to: f64,
    step: u32,
}

impl Fade {
    fn value(&self) -> u32 {
        let t = f64::from(self.step) / f64::from(FADE_STEPS);
        (self.from + (self.to - self.from) * t).round() as u32
    }
}

/// Fades toward the target temperature and releases the outputs once neutral.
struct Applier {
    sender: calloop::channel::Sender<gamma::Cmd>,
    /// Temperature currently on screen, or `None` when the outputs are released.
    current: Option<u32>,
    /// Temperature to end at, or `None` to release the outputs.
    target: Option<u32>,
    fade: Option<Fade>,
}

impl Applier {
    fn new() -> Self {
        Self {
            sender: gamma::run(),
            current: None,
            target: None,
            fade: None,
        }
    }

    fn retarget(&mut self, target: Option<u32>) {
        if target == self.target {
            return;
        }
        self.target = target;
        let from = self.current.unwrap_or(NEUTRAL_TEMPERATURE);
        let to = target.unwrap_or(NEUTRAL_TEMPERATURE);
        self.fade = (from != to || target != self.current).then(|| Fade {
            from: f64::from(from),
            to: f64::from(to),
            step: 0,
        });
    }

    /// Applies the next fade step. The last step settles on the target.
    fn step(&mut self) {
        let Some(fade) = self.fade.as_mut() else {
            return;
        };
        fade.step += 1;
        if fade.step >= FADE_STEPS {
            self.fade = None;
            self.send(self.target);
        } else {
            let value = fade.value();
            self.send(Some(value));
        }
    }

    fn send(&mut self, temperature: Option<u32>) {
        if temperature == self.current {
            return;
        }
        self.current = temperature;
        // The gamma thread logs once if night light is unavailable; ignore send errors.
        let _ = self.sender.send(gamma::Cmd::Set(temperature));
    }
}

/// Watches the night light config, location and clock, and keeps the display's color
/// temperature in step with the schedule. Each message on `config_rx` means the
/// config changed on disk.
pub async fn watch_night_light(mut config_rx: tokio::sync::mpsc::Receiver<()>) {
    let mut config = load_config();
    let mut applier = Applier::new();

    let geodata = crate::location::decode_geodata();
    let (_location_handle, location_updates) = crate::location::receive_timezones();
    futures::pin_mut!(location_updates);

    let (_time_handle, mut time_changes) = match crate::time::watch_time_changes().await {
        Ok((handle, stream)) => (Some(handle), Some(stream)),
        Err(err) => {
            log::warn!("Night light will not notice suspend or clock changes: {err:?}");
            (None, None)
        }
    };

    let mut coords: Option<(f64, f64)> = None;
    let mut sun: Option<SunriseSunset> = None;
    let fade_interval = FADE_DURATION / FADE_STEPS;

    loop {
        let (active, next) = evaluate(&config, sun.as_mut());
        applier.retarget(active.then(|| config.clamped_temperature()));

        let deadline = Instant::now() + MAX_SLEEP;
        let deadline = next.map_or(deadline, |next| next.min(deadline));
        let fading = applier.fade.is_some();

        tokio::select! {
            changed = config_rx.recv() => {
                if changed.is_none() {
                    // The daemon is shutting down.
                    return;
                }
                config = load_config();
            }

            Some(timezone) = location_updates.next() => {
                let Ok(timezone) = timezone else { continue };
                let Some(&GeoPosition { latitude, longitude }) = geodata.get(&timezone) else {
                    log::error!("Night light has no location for timezone {timezone}");
                    continue;
                };
                coords = Some((latitude, longitude));
                sun = SunriseSunset::new(latitude, longitude, None)
                    .inspect_err(|err| log::error!("Failed to calculate sunrise and sunset: {err:?}"))
                    .ok();
            }

            Some(_) = async {
                match time_changes.as_mut() {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                // Suspend and clock steps leave monotonic deadlines wrong; recompute.
                if let Some((latitude, longitude)) = coords {
                    sun = SunriseSunset::new(latitude, longitude, None).ok();
                }
            }

            () = tokio::time::sleep(fade_interval), if fading => applier.step(),

            () = tokio::time::sleep_until(deadline), if !fading => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn t(h: u32, m: u32) -> NaiveTime {
        NaiveTime::from_hms_opt(h, m, 0).unwrap()
    }

    fn dt(day: u32, h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, day)
            .unwrap()
            .and_time(t(h, m))
    }

    #[test]
    fn custom_same_day() {
        let (start, end) = (t(9, 0), t(17, 0));
        assert!(!custom_active(t(8, 59), start, end));
        assert!(custom_active(t(9, 0), start, end));
        assert!(custom_active(t(12, 0), start, end));
        assert!(!custom_active(t(17, 0), start, end));
    }

    #[test]
    fn custom_wraps_midnight() {
        let (start, end) = (t(20, 0), t(7, 0));
        assert!(custom_active(t(20, 0), start, end));
        assert!(custom_active(t(23, 59), start, end));
        assert!(custom_active(t(0, 0), start, end));
        assert!(custom_active(t(6, 59), start, end));
        assert!(!custom_active(t(7, 0), start, end));
        assert!(!custom_active(t(12, 0), start, end));
    }

    #[test]
    fn custom_empty_span_is_never_active() {
        assert!(!custom_active(t(8, 0), t(8, 0), t(8, 0)));
        assert!(!custom_active(t(9, 0), t(8, 0), t(8, 0)));
    }

    #[test]
    fn next_transition() {
        let (start, end) = (t(20, 0), t(7, 0));
        assert_eq!(
            next_custom_transition(dt(18, 12, 0), start, end),
            dt(18, 20, 0)
        );
        assert_eq!(
            next_custom_transition(dt(18, 20, 0), start, end),
            dt(19, 7, 0)
        );
        assert_eq!(
            next_custom_transition(dt(18, 23, 0), start, end),
            dt(19, 7, 0)
        );
        assert_eq!(
            next_custom_transition(dt(19, 3, 0), start, end),
            dt(19, 7, 0)
        );
        assert_eq!(
            next_custom_transition(dt(19, 7, 0), start, end),
            dt(19, 20, 0)
        );
    }

    #[test]
    fn clock_time_clamps() {
        assert_eq!(clock_time((25, 70)), t(23, 59));
        assert_eq!(clock_time((7, 30)), t(7, 30));
    }

    #[test]
    fn fade_interpolates() {
        let mut fade = Fade {
            from: 6500.0,
            to: 4000.0,
            step: 0,
        };
        assert_eq!(fade.value(), 6500);
        fade.step = FADE_STEPS / 2;
        assert_eq!(fade.value(), 5250);
        fade.step = FADE_STEPS;
        assert_eq!(fade.value(), 4000);
    }
}
