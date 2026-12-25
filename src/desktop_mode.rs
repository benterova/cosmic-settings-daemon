// SPDX-License-Identifier: GPL-3.0-only

//! Switches a tablet between tablet mode and desktop mode.
//!
//! The key `desktop_mode` of the tablet config says what is wanted. It is written by the shade, by
//! hand, or here, when a keyboard and a pointer are attached or removed. This is the only place
//! that passes the mode on to the parts of the desktop, which all follow their configs live.

use std::io;
use std::process::{Output, Stdio};
use std::time::Duration;

use cosmic_config::{Config, ConfigGet, ConfigSet, CosmicConfigEntry, Error};
use cosmic_settings_daemon_config::{TABLET_NAME, Tablet};
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::process::Command;
use tokio::sync::mpsc::Receiver;
use tokio::time::Instant;

const COMP: &str = "com.system76.CosmicComp";
const TABLET_MODE: &str = "tablet_mode";
/// State key: whether a keyboard and a pointer were attached when the daemon last looked. Keeps a
/// mode that was chosen by hand over a restart with the same devices.
const PERIPHERALS: &str = "peripherals";

/// Tablet mode seldom needs these. They start when they are opened, but do not end by themselves.
const ON_DEMAND: [&str; 3] = [
    "cosmic-launcher.service",
    "cosmic-app-library.service",
    "cosmic-workspaces.service",
];

/// One device makes several events, and a Bluetooth keyboard may be away for a moment.
const SETTLE: Duration = Duration::from_secs(2);

fn set<T>(config: &Config, key: &str, value: T) -> Result<(), Error>
where
    T: PartialEq + Serialize + DeserializeOwned,
{
    if config.get::<T>(key).is_ok_and(|current| current == value) {
        return Ok(());
    }
    config.set(key, value)
}

/// The panels to show. Only the dock depends on the mode, others stay as they are.
fn panels(mut entries: Vec<String>, desktop: bool) -> Vec<String> {
    entries.retain(|entry| entry != "Dock");
    if desktop {
        entries.push("Dock".into());
    }
    entries
}

fn apply(desktop: bool) -> Result<(), Error> {
    log::info!(
        "Switching to {} mode",
        if desktop { "desktop" } else { "tablet" }
    );

    for id in [
        "com.system76.CosmicAppLibrary",
        "com.system76.CosmicWorkspaces",
    ] {
        set(&Config::new(id, 1)?, TABLET_MODE, !desktop)?;
    }

    // COSMIC applications hide their close button too when both are off.
    let toolkit = Config::new("com.system76.CosmicTk", 1)?;
    set(&toolkit, "show_minimize", desktop)?;
    set(&toolkit, "show_maximize", desktop)?;

    let panel = Config::new("com.system76.CosmicPanel", 1)?;
    let entries = panel
        .get::<Vec<String>>("entries")
        .unwrap_or_else(|_| vec!["Panel".into()]);
    set(&panel, "entries", panels(entries, desktop))?;

    // The keyboard no longer opens by itself, but its tile in the shade still works.
    let keyboard = Config::new_state("com.system76.CosmicOSK", 1)?;
    set(&keyboard, "ime_activation", !desktop)?;
    if desktop {
        set(&keyboard, "always_shown", false)?;
    }

    // Last, because `in_tablet_mode` reads this one: an interrupted switch is completed later.
    set(&Config::new(COMP, 1)?, TABLET_MODE, !desktop)
}

/// Asks systemd to stop a program that was only started for desktop mode. The programs that were
/// opened from it go on, because its unit has `KillMode=process`.
async fn stop_on_demand(systemctl: &str, unit: &str) -> io::Result<Output> {
    Command::new(systemctl)
        .args(["--user", "--no-block", "stop", unit])
        .stdin(Stdio::null())
        .output()
        .await
}

fn in_tablet_mode() -> bool {
    Config::new(COMP, 1).is_ok_and(|config| config.get(TABLET_MODE).unwrap_or(false))
}

fn load() -> Tablet {
    Tablet::config().map_or_else(
        |_| Tablet::default(),
        |config| Tablet::get_entry(&config).unwrap_or_else(|(_, tablet)| tablet),
    )
}

/// What an input device is good for: `(typing, pointing)`. udev calls something a keyboard only
/// if it has the letter keys, so power buttons and headsets are none.
fn abilities(device: &udev::Device) -> (bool, bool) {
    let has = |property| {
        device
            .property_value(property)
            .is_some_and(|value| value == "1")
    };
    // Programs that inject input. Bluetooth keyboards are elsewhere, below virtual/misc/uhid.
    if device.syspath().starts_with("/sys/devices/virtual/input") {
        return (false, false);
    }
    (
        has("ID_INPUT_KEYBOARD"),
        has("ID_INPUT_MOUSE") || has("ID_INPUT_TOUCHPAD"),
    )
}

fn peripherals_attached() -> io::Result<bool> {
    let mut enumerator = udev::Enumerator::new()?;
    enumerator.match_subsystem("input")?;
    let (mut typing, mut pointing) = (false, false);
    for device in enumerator.scan_devices()? {
        let (types, points) = abilities(&device);
        typing |= types;
        pointing |= points;
    }
    Ok(typing && pointing)
}

fn monitor() -> io::Result<AsyncFd<udev::MonitorSocket>> {
    let socket = udev::MonitorBuilder::new()?
        .match_subsystem("input")?
        .listen()?;
    // SAFETY: AsyncFd takes ownership of the socket, so it stays open while it is registered.
    unsafe { AsyncFd::register_with_interest(socket, Interest::READABLE) }
        .map_err(|err| io::Error::other(err.to_string()))
}

/// Waits until input devices came or went. Never returns without a monitor.
async fn devices_changed(monitor: Option<&AsyncFd<udev::MonitorSocket>>) {
    let Some(monitor) = monitor else {
        return std::future::pending().await;
    };
    match monitor.readable().await {
        Ok(mut guard) => {
            guard.get_inner().iter().for_each(drop);
            guard.clear_ready();
        }
        Err(err) => {
            log::error!("Cannot watch input devices: {err}");
            std::future::pending().await
        }
    }
}

/// Follows `desktop_mode`. Each message on `config_rx` means the tablet config changed on disk.
pub async fn watch_desktop_mode(mut config_rx: Receiver<()>) {
    let mut config = load();
    // On an ordinary computer neither is set, and nothing here may touch its settings.
    while !config.desktop_mode && !in_tablet_mode() {
        if config_rx.recv().await.is_none() {
            return;
        }
        config = load();
    }

    let monitor = monitor()
        .inspect_err(|err| log::error!("Cannot watch input devices: {err}"))
        .ok();
    let state = Config::new_state(TABLET_NAME, Tablet::VERSION).ok();
    // Also look at the start: devices may have changed while the tablet was off.
    let mut look_at = Some(Instant::now() + SETTLE);

    loop {
        if config.desktop_mode == in_tablet_mode() {
            match apply(config.desktop_mode) {
                Err(err) => log::error!("Failed to switch the mode: {err}"),
                Ok(()) if !config.desktop_mode => {
                    // One call each: systemctl can refuse them all when one was never opened
                    for unit in ON_DEMAND {
                        match stop_on_demand("systemctl", unit).await {
                            Ok(output) => log::debug!("Stopped {unit}: {output:?}"),
                            Err(err) => log::error!("Cannot run systemctl: {err}"),
                        }
                    }
                }
                Ok(()) => {}
            }
        }

        tokio::select! {
            changed = config_rx.recv() => {
                if changed.is_none() {
                    return;
                }
                config = load();
            }
            () = devices_changed(monitor.as_ref()) => look_at = Some(Instant::now() + SETTLE),
            () = async { tokio::time::sleep_until(look_at.unwrap()).await }, if look_at.is_some() => {
                look_at = None;
                let attached = match peripherals_attached() {
                    Ok(attached) => attached,
                    Err(err) => {
                        log::error!("Cannot list input devices: {err}");
                        continue;
                    }
                };
                let Some(state) = &state else { continue };
                if attached == state.get(PERIPHERALS).unwrap_or(false) {
                    continue;
                }
                if let Err(err) = state.set(PERIPHERALS, attached) {
                    log::error!("Failed to remember the input devices: {err}");
                }
                if config.auto_desktop_mode && config.desktop_mode != attached {
                    log::info!("Keyboard and pointer attached: {attached}");
                    config.desktop_mode = attached;
                    if let Err(err) = Tablet::config().and_then(|c| c.set("desktop_mode", attached)) {
                        log::error!("Failed to save the mode: {err}");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{panels, stop_on_demand};

    #[test]
    fn only_the_dock_depends_on_the_mode() {
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(panels(names(&["Panel"]), true), names(&["Panel", "Dock"]));
        assert_eq!(
            panels(names(&["Panel", "Dock"]), true),
            names(&["Panel", "Dock"])
        );
        assert_eq!(
            panels(names(&["Dock", "Mine", "Panel"]), false),
            names(&["Mine", "Panel"])
        );
    }

    #[tokio::test]
    async fn stops_a_program_that_starts_on_demand() {
        let output = stop_on_demand("echo", "cosmic-launcher.service")
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            "--user --no-block stop cosmic-launcher.service\n"
        );
    }
}
