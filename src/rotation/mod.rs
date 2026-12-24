// SPDX-License-Identifier: GPL-3.0-only

//! Turns the built-in display with the device.
//!
//! Reads the orientation from iio-sensor-proxy and hands the matching transform to the output
//! thread in [`output`]. The sensor is claimed only while automatic rotation is on, not locked,
//! and a built-in display is in use, because it measures for as long as somebody claims it.

mod output;
mod speakers;

use std::time::Duration;

use cctk::wayland_client::protocol::wl_output::Transform;
use cosmic_config::CosmicConfigEntry;
use cosmic_settings_daemon_config::Tablet;
use futures::StreamExt;
use tokio::time::Instant;
use zbus::fdo::PropertiesProxy;
use zbus::names::InterfaceName;

/// How long an orientation has to last before the display turns
const DEBOUNCE: Duration = Duration::from_millis(600);

/// How long to wait before the first new attempt when there is no sensor to claim. The wait
/// doubles up to [`RETRY_MAX`].
const RETRY: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

#[zbus::proxy(
    interface = "net.hadess.SensorProxy",
    default_service = "net.hadess.SensorProxy",
    default_path = "/net/hadess/SensorProxy"
)]
trait SensorProxy {
    fn claim_accelerometer(&self) -> zbus::Result<()>;
    fn release_accelerometer(&self) -> zbus::Result<()>;

    #[zbus(property)]
    fn has_accelerometer(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn accelerometer_orientation(&self) -> zbus::Result<String>;
}

/// The transform for an orientation reported by iio-sensor-proxy, or `None` when the device lies
/// flat or the orientation is unknown. `right-up` means that the right edge of the panel, as it
/// scans out without a transform, points up.
///
/// `offset` in degrees and `invert` correct a sensor that is mounted differently than the kernel
/// says: `invert` swaps the two directions of rotation, then `offset` is added.
fn transform_for(orientation: &str, offset: u16, invert: bool) -> Option<Transform> {
    let degrees = match orientation {
        "normal" => 0,
        "left-up" => 90,
        "bottom-up" => 180,
        "right-up" => 270,
        _ => return None,
    };
    let degrees = if invert { 360 - degrees } else { degrees };
    // Round a mistyped offset to a quarter turn
    let quarters = degrees / 90 + (u32::from(offset) + 45) / 90;
    Some(match quarters % 4 {
        0 => Transform::Normal,
        1 => Transform::_90,
        2 => Transform::_180,
        _ => Transform::_270,
    })
}

fn load_config() -> Tablet {
    match Tablet::config() {
        Ok(config) => Tablet::get_entry(&config).unwrap_or_else(|(errs, entry)| {
            for err in errs.into_iter().filter(cosmic_config::Error::is_err) {
                log::error!("Failed to read the tablet config: {err}");
            }
            entry
        }),
        Err(err) => {
            log::error!("Failed to open the tablet config: {err}");
            Tablet::default()
        }
    }
}

/// Watches the tablet config and the accelerometer, and turns the built-in display. Each message
/// on `config_rx` means the config changed on disk.
pub async fn watch_rotation(mut config_rx: tokio::sync::mpsc::Receiver<()>) {
    let mut config = load_config();
    // Without automatic rotation there is no Wayland or D-Bus connection either
    while !config.auto_rotate {
        if config_rx.recv().await.is_none() {
            return;
        }
        config = load_config();
    }

    let Some(conn) = crate::utils::zbus_system_connection().await else {
        log::warn!("Automatic rotation is unavailable: no system bus");
        return;
    };
    if let Err(err) = rotate(&conn, config, config_rx).await {
        log::warn!("Automatic rotation is unavailable: {err}");
    }
}

async fn sleep_until(instant: Option<Instant>) {
    match instant {
        Some(instant) => tokio::time::sleep_until(instant).await,
        None => std::future::pending().await,
    }
}

/// Asks the sensor daemon itself, because the cached value may be from before it restarted.
async fn has_accelerometer(properties: &PropertiesProxy<'_>) -> zbus::Result<bool> {
    let interface = InterfaceName::from_static_str_unchecked("net.hadess.SensorProxy");
    let value = properties.get(interface, "HasAccelerometer").await?;
    Ok(bool::try_from(value)?)
}

async fn read_orientation(properties: &PropertiesProxy<'_>) -> zbus::Result<String> {
    let interface = InterfaceName::from_static_str_unchecked("net.hadess.SensorProxy");
    let value = properties
        .get(interface, "AccelerometerOrientation")
        .await?;
    Ok(String::try_from(value)?)
}

async fn rotate(
    conn: &zbus::Connection,
    mut config: Tablet,
    mut config_rx: tokio::sync::mpsc::Receiver<()>,
) -> zbus::Result<()> {
    let sensor = SensorProxyProxy::new(conn).await?;
    let properties = PropertiesProxy::builder(conn)
        .destination(sensor.inner().destination())
        .path(sensor.inner().path())
        .build()
        .await?;
    let mut owners = sensor.inner().receive_owner_changed().await?;
    let mut available = sensor.receive_has_accelerometer_changed().await;
    let mut orientations = sensor.receive_accelerometer_orientation_changed().await;

    let (display, mut internal_rx) = output::run();
    let mut internal = false;
    let mut claimed = false;
    // The sensor daemon forgets its clients when it restarts, and finds its sensors only some time
    // after it is on the bus. Until then it accepts a claim without an effect or an error.
    let mut retry = true;
    let mut retry_at: Option<Instant> = None;
    let mut wait = RETRY;
    let mut orientation = String::new();
    let mut deadline: Option<Instant> = None;

    loop {
        let wanted = config.auto_rotate && !config.rotation_lock && internal;
        if wanted && !claimed && retry {
            retry = false;
            let claim = match has_accelerometer(&properties).await {
                Ok(true) => sensor.claim_accelerometer().await,
                Ok(false) => Err(zbus::Error::Failure("the sensor is not there yet".into())),
                Err(err) => Err(err),
            };
            match claim {
                Ok(()) => {
                    claimed = true;
                    retry_at = None;
                    wait = RETRY;
                    log::info!("Claimed the accelerometer");
                    // The device may have been turned while nobody was looking. The sensor
                    // daemon tells only clients with a claim, so the cached value is of no use.
                    if let Ok(now) = read_orientation(&properties).await {
                        orientation = now;
                        deadline = Some(Instant::now() + DEBOUNCE);
                    }
                }
                Err(err) => {
                    log::info!("No accelerometer to claim: {err}");
                    retry_at = Some(Instant::now() + wait);
                    wait = (wait * 2).min(RETRY_MAX);
                }
            }
        } else if !wanted {
            retry = true;
            retry_at = None;
            wait = RETRY;
            deadline = None;
            if claimed {
                claimed = false;
                log::info!("Released the accelerometer");
                if let Err(err) = sensor.release_accelerometer().await {
                    log::warn!("Failed to release the accelerometer: {err}");
                }
            }
        }

        tokio::select! {
            changed = config_rx.recv() => {
                if changed.is_none() {
                    // The daemon is shutting down.
                    return Ok(());
                }
                config = load_config();
                // A changed correction applies at once
                if claimed {
                    deadline = Some(Instant::now());
                }
            }

            present = internal_rx.recv() => match present {
                Some(present) => internal = present,
                // The output thread logged why
                None => {
                    if claimed {
                        _ = sensor.release_accelerometer().await;
                    }
                    return Ok(());
                }
            },

            Some(owner) = owners.next() => {
                claimed = false;
                retry = owner.is_some();
                retry_at = None;
                wait = RETRY;
            }

            Some(changed) = available.next() => {
                if changed.get().await.unwrap_or(false) {
                    // A claim from before the sensor was there counts for nothing
                    claimed = false;
                    retry = true;
                }
            }

            Some(changed) = orientations.next() => {
                if let Ok(now) = changed.get().await && claimed {
                    orientation = now;
                    deadline = Some(Instant::now() + DEBOUNCE);
                }
            }

            () = sleep_until(retry_at) => {
                retry_at = None;
                retry = true;
            }

            () = sleep_until(deadline) => {
                deadline = None;
                let transform =
                    transform_for(&orientation, config.rotation_offset, config.rotation_invert);
                if let Some(transform) = transform {
                    log::debug!("Orientation {orientation}: transform {transform:?}");
                    _ = display.send(output::Cmd::Rotate(transform));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landscape_is_right_up() {
        // The panel is portrait, and landscape uses a transform of 270 degrees
        assert_eq!(transform_for("normal", 0, false), Some(Transform::Normal));
        assert_eq!(transform_for("left-up", 0, false), Some(Transform::_90));
        assert_eq!(transform_for("bottom-up", 0, false), Some(Transform::_180));
        assert_eq!(transform_for("right-up", 0, false), Some(Transform::_270));
    }

    #[test]
    fn unknown_orientations_change_nothing() {
        assert_eq!(transform_for("undefined", 0, false), None);
        assert_eq!(transform_for("", 90, true), None);
    }

    #[test]
    fn offset_turns_and_invert_mirrors() {
        assert_eq!(transform_for("normal", 90, false), Some(Transform::_90));
        assert_eq!(
            transform_for("right-up", 90, false),
            Some(Transform::Normal)
        );
        assert_eq!(transform_for("right-up", 360, false), Some(Transform::_270));
        assert_eq!(transform_for("normal", 0, true), Some(Transform::Normal));
        assert_eq!(transform_for("left-up", 0, true), Some(Transform::_270));
        assert_eq!(transform_for("bottom-up", 0, true), Some(Transform::_180));
        assert_eq!(transform_for("left-up", 180, true), Some(Transform::_90));
        // Not a quarter turn
        assert_eq!(transform_for("normal", 91, false), Some(Transform::_90));
        assert_eq!(
            transform_for("normal", u16::MAX, false),
            Some(Transform::Normal)
        );
    }

    #[test]
    fn every_correction_reaches_every_transform() {
        for offset in [0, 90, 180, 270] {
            for invert in [false, true] {
                let mut degrees: Vec<u32> = ["normal", "left-up", "bottom-up", "right-up"]
                    .iter()
                    .map(|o| u32::from(transform_for(o, offset, invert).unwrap()))
                    .collect();
                degrees.sort_unstable();
                assert_eq!(degrees, [0, 1, 2, 3]);
            }
        }
    }
}
