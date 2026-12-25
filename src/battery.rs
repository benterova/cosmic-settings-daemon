use futures::FutureExt;
use notify_rust::Notification;
use std::path::Path;
use std::pin::Pin;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Receiver;
use tokio_stream::StreamExt;
use upower_zbus::{BatteryLevel, BatteryType, DeviceProxy, UPowerProxy};

pub type OnBatteryFn = Box<dyn Fn(bool) -> Pin<Box<dyn Future<Output = bool>>>>;

// TODO: Add config parameter for changing the preferred sound theme.

/// If a battery is detected, begin watching for on_battery events from upower.
async fn watch_battery_plug_events(
    conn: &zbus::Connection,
    upower: &UPowerProxy<'static>,
) -> (bool, OnBatteryFn) {
    let line_power_paths = match upower.enumerate_devices().await {
        Ok(devices) => devices
            .into_iter()
            .filter(|device_path| {
                device_path
                    .rsplit_once('/')
                    .is_some_and(|(_, name)| name.starts_with("line_power"))
            })
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };

    let mut line_power_devices = Vec::new();
    for path in line_power_paths {
        if let Ok(device) = DeviceProxy::new(conn, path).await {
            line_power_devices.push(device);
        }
    }

    if line_power_devices.is_empty() {
        return (
            false,
            Box::new(|_on_battery: bool| futures::future::pending::<bool>().boxed()),
        );
    }

    let is_on_battery = !any_line_power_online(&line_power_devices).await;

    let mut online_changes = futures::stream::SelectAll::new();
    for device in &line_power_devices {
        online_changes.push(device.receive_online_changed().await);
    }

    let (battery_plugged_tx, battery_plugged_rx) = tokio::sync::watch::channel(is_on_battery);
    tokio::task::spawn_local(async move {
        let mut debounce_task: Option<tokio::task::JoinHandle<bool>> = None;
        loop {
            if online_changes.next().await.is_none() {
                continue;
            }

            let on_battery = !any_line_power_online(&line_power_devices).await;

            // Cancel pending message-sending task if it is still waiting.
            if let Some(task) = debounce_task.take() {
                task.abort();

                // Break from this task if there was an error sending a message.
                if let Ok(true) = task.await {
                    break;
                }
            }

            // Delay message-sending with a task that waits a moment before sending. The charger driver already waits for the plug to settle.
            let battery_plugged_tx = battery_plugged_tx.clone();
            debounce_task = Some(tokio::task::spawn_local(async move {
                tokio::time::sleep(Duration::from_millis(80)).await;
                battery_plugged_tx.send(on_battery).is_err()
            }));
        }
    });

    let watch_fn: OnBatteryFn = Box::new(move |on_battery: bool| {
        let mut battery_plugged_rx = battery_plugged_rx.clone();
        Box::pin(async move {
            _ = battery_plugged_rx.wait_for(|&v| v != on_battery).await;
            *battery_plugged_rx.borrow_and_update()
        })
    });

    (is_on_battery, watch_fn)
}

/// Whether any line power device reports being online.
async fn any_line_power_online(devices: &[DeviceProxy<'static>]) -> bool {
    for device in devices {
        if let Ok(true) = device.online().await {
            return true;
        }
    }

    false
}

pub async fn low_power_monitor() {
    let Some(conn) = crate::utils::zbus_system_connection().await else {
        return;
    };

    let Ok(upower) = UPowerProxy::new(&conn).await else {
        return;
    };

    let Ok(device) = upower.get_display_device().await else {
        return;
    };
    if !matches!(device.type_().await, Ok(BatteryType::Battery)) {
        return;
    }

    let mut current_battery = BatteryLevel::Full;
    let mut last_critical_notification = Instant::now();
    let mut last_low_notification = last_critical_notification;
    let mut percent_changed_stream = device.receive_percentage_changed().await;
    let (mut is_on_battery, battery_plug_watch) = watch_battery_plug_events(&conn, &upower).await;

    let (nag_tx, nag_rx) = tokio::sync::mpsc::channel(1);
    tokio::task::spawn_local(critical_battery_nag(nag_rx, || {
        crate::pipewire::play_sound("Pop", "battery-low")
    }));

    loop {
        tokio::select! {
            _ = battery_plug_watch(is_on_battery) => {
                is_on_battery = !is_on_battery;
                on_ac_plug(!is_on_battery, current_battery);

                if BatteryLevel::Critical == current_battery {
                    let _res = nag_tx.send(is_on_battery).await;
                }
            },

            result = percent_changed_stream.next() => {
                let Some(message) = result else {
                    break
                };

                if let Ok(new_percent) = message.get().await {
                    match new_percent {
                        percent if percent < 10.0 => {
                            if current_battery == BatteryLevel::Critical {
                                continue
                            }

                            current_battery = BatteryLevel::Critical;
                            let _res = nag_tx.send(is_on_battery).await;

                            let now = Instant::now();
                            if now.duration_since(last_critical_notification) > Duration::from_secs(30) {
                                last_critical_notification = now;
                                let _res = Notification::new()
                                    .appname("")
                                    .summary("Battery Critical")
                                    .icon("dialog-warning-symbolic")
                                    .urgency(notify_rust::Urgency::Critical)
                                    .timeout(Duration::from_secs(30))
                                    .show_async()
                                    .await;
                            }
                        }

                        percent if percent < 20.0 => {
                            if matches!(current_battery, BatteryLevel::Low | BatteryLevel::Critical) {
                                let _res = nag_tx.send(false).await;
                                current_battery = BatteryLevel::Low;
                                continue;
                            }

                            current_battery = BatteryLevel::Low;
                            crate::pipewire::play_sound("Pop", "battery-caution");

                            let now = Instant::now();
                            if now.duration_since(last_low_notification) > Duration::from_secs(5) {
                                last_low_notification = now;
                                let _res = Notification::new()
                                    .appname("")
                                    .summary("Battery Low")
                                    .icon("dialog-warning-symbolic")
                                    .urgency(notify_rust::Urgency::Normal)
                                    .timeout(Duration::from_secs(5))
                                    .show_async()
                                    .await;
                            }
                        }

                        100.0 => {
                            if matches!(current_battery, BatteryLevel::Critical) {
                                let _res = nag_tx.send(false).await;
                            }

                            current_battery = BatteryLevel::Full;
                            crate::pipewire::play_sound("Pop", "battery-full");
                        }

                        _ => {
                            if matches!(current_battery, BatteryLevel::Critical) {
                                let _res = nag_tx.send(false).await;
                            }

                            current_battery = BatteryLevel::Normal
                        },
                    }
                }
            }
        }
    }
}

const CRITICAL_SOUNDS: u32 = 3;
const FIRST_CRITICAL_SOUND_DELAY: Duration = Duration::from_secs(3);
const CRITICAL_SOUND_INTERVAL: Duration = Duration::from_secs(30);

/// Sound the critical battery alert a few times. `true` means the battery is critical and
/// discharging, which starts the count again. `false` stops the alert.
async fn critical_battery_nag(mut watch: Receiver<bool>, mut play: impl FnMut()) {
    let mut left = 0;
    let mut delay = FIRST_CRITICAL_SOUND_DELAY;
    loop {
        tokio::select! {
            message = watch.recv() => {
                let Some(discharging) = message else { break };
                left = if discharging { CRITICAL_SOUNDS } else { 0 };
                delay = FIRST_CRITICAL_SOUND_DELAY;
            }
            () = tokio::time::sleep(delay), if left > 0 => {
                play();
                left -= 1;
                delay = CRITICAL_SOUND_INTERVAL;
            }
        }
    }
}

/// Play a power plug sound on an AC plug event.
fn on_ac_plug(is_plugged: bool, battery_level: BatteryLevel) {
    let (theme, sound) = if is_plugged {
        ("freedesktop", "power-plug")
    } else if Path::new("/usr/share/sounds/Pop/").exists()
        && matches!(battery_level, BatteryLevel::Low | BatteryLevel::Critical)
    {
        ("Pop", "power-unplug-battery-low")
    } else {
        ("freedesktop", "power-unplug")
    };

    crate::pipewire::play_sound(theme, sound);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[tokio::test(start_paused = true)]
    async fn critical_alert_stops_after_a_few_sounds() {
        let played = Rc::new(Cell::new(0));
        let count = played.clone();
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        let script = async move {
            let wait = |seconds| tokio::time::sleep(Duration::from_secs(seconds));

            tx.send(true).await.unwrap();
            wait(4).await;
            assert_eq!(played.get(), 1);
            wait(600).await;
            assert_eq!(played.get(), 3);

            // Unplugged again while still critical.
            tx.send(true).await.unwrap();
            wait(4).await;
            assert_eq!(played.get(), 4);

            // Charging, between two sounds.
            tx.send(false).await.unwrap();
            wait(600).await;
            assert_eq!(played.get(), 4);
        };

        tokio::join!(
            critical_battery_nag(rx, move || count.set(count.get() + 1)),
            script
        );
    }
}
