use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::sync::LazyLock;

use futures::Stream;
pub use geonames::GeoPosition;
use inotify::{EventMask, Inotify, WatchMask};
use tokio::io::Interest;
use tokio::io::unix::AsyncFd;
use tokio::sync::watch;

static GEODATA: &[u8] = include_bytes!("../data/timezone-geodata.bitcode-v0-6");

/// Decodes the embedded geodata containing the largest cities nearest each timezone.
pub fn decode_geodata() -> BTreeMap<String, GeoPosition> {
    match geonames::bitcode::decode(GEODATA) {
        Ok(ok) => ok,
        Err(err) => {
            log::error!("failed to decode timezone geodata: {}", err);
            BTreeMap::new()
        }
    }
}

/// Get a stream of timezone updates: the current one first, then one per change of
/// `/etc/localtime`.
pub fn receive_timezones() -> impl Stream<Item = io::Result<String>> {
    // One inotify watch for every caller.
    static CHANGES: LazyLock<watch::Sender<()>> = LazyLock::new(|| {
        let changes = watch::Sender::new(());
        match watch_localtime(Path::new("/etc")) {
            Ok(inotify) => {
                tokio::spawn(forward_localtime_changes(inotify, changes.clone()));
            }
            Err(err) => log::error!("Failed to watch for timezone changes: {err}"),
        }
        changes
    });

    let mut rx = CHANGES.subscribe();
    rx.mark_changed();

    futures::stream::unfold(rx, |mut rx| async move {
        rx.changed().await.ok()?;
        Some((read_timezone(Path::new("/etc/localtime")), rx))
    })
}

fn read_timezone(timezone_path: &Path) -> io::Result<String> {
    let mut zoneinfo_path = timezone_path.read_link()?;

    // The zoneinfo path may require resolving twice to get the correct geoname timezone.
    if let Ok(path) = zoneinfo_path.read_link() {
        zoneinfo_path = path;
    }

    Ok(timezone_from_path(&zoneinfo_path))
}

/// Watches the directory rather than `localtime` itself, because an inotify watch on a
/// symlink follows it. A new timezone is a new link, either created or renamed into place.
fn watch_localtime(directory: &Path) -> io::Result<AsyncFd<Inotify>> {
    let inotify = Inotify::init()?;
    inotify
        .watches()
        .add(directory, WatchMask::CREATE | WatchMask::MOVED_TO)?;
    // SAFETY: AsyncFd takes ownership of the inotify instance, so its descriptor stays open.
    let inotify = unsafe { AsyncFd::register_with_interest(inotify, Interest::READABLE) };
    inotify.map_err(|why| io::Error::other(why.to_string()))
}

/// Waits until `localtime` is replaced in the watched directory.
async fn localtime_changed(inotify: &mut AsyncFd<Inotify>) -> io::Result<()> {
    let mut buffer = [0; 1024];
    loop {
        let mut ready = inotify.readable_mut().await?;
        let changed = match ready.get_inner_mut().read_events(&mut buffer) {
            Ok(events) => events.into_iter().any(|event| {
                // After an overflow the event may have been dropped, so read the link again.
                event.mask.contains(EventMask::Q_OVERFLOW)
                    || event.name == Some(OsStr::new("localtime"))
            }),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                ready.clear_ready();
                false
            }
            Err(err) => return Err(err),
        };

        if changed {
            return Ok(());
        }
    }
}

async fn forward_localtime_changes(mut inotify: AsyncFd<Inotify>, changes: watch::Sender<()>) {
    loop {
        if let Err(err) = localtime_changed(&mut inotify).await {
            log::error!("Stopped watching for timezone changes: {err}");
            return;
        }
        changes.send_replace(());
    }
}

/// Get timezone from a zoneinfo path
fn timezone_from_path(path: &Path) -> String {
    path.components()
        .rev()
        .take_while(|component| {
            component.as_os_str() != "zoneinfo" && component.as_os_str() != ".."
        })
        .fold(String::new(), |buffer, component| {
            let name = component.as_os_str().to_str().unwrap();
            if buffer.is_empty() {
                name.to_owned()
            } else {
                [name, "/", &buffer].concat()
            }
        })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    #[test]
    fn timezone_from_path() {
        let mut path = Path::new("/usr/share/zoneinfo/America/Denver");
        assert_eq!(
            super::timezone_from_path(path),
            String::from("America/Denver")
        );

        path = Path::new("../Pacific/Honolulu");
        assert_eq!(
            super::timezone_from_path(path),
            String::from("Pacific/Honolulu")
        );
    }

    #[tokio::test]
    async fn only_a_new_localtime_link_counts() {
        use std::os::unix::fs::symlink;
        use std::time::Duration;

        let directory =
            std::env::temp_dir().join(format!("cosmic-localtime-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir(&directory).unwrap();
        let mut inotify = super::watch_localtime(&directory).unwrap();
        let localtime = directory.join("localtime");
        let wait = Duration::from_millis(200);

        std::fs::write(directory.join("adjtime"), "").unwrap();
        let other = tokio::time::timeout(wait, super::localtime_changed(&mut inotify)).await;
        assert!(other.is_err());

        // Created in place, as `ln -sf` does.
        symlink("/usr/share/zoneinfo/America/Denver", &localtime).unwrap();
        tokio::time::timeout(wait, super::localtime_changed(&mut inotify))
            .await
            .unwrap()
            .unwrap();

        // Renamed over the old link, as timedated does.
        let temporary = directory.join("localtime.new");
        symlink("/usr/share/zoneinfo/Pacific/Honolulu", &temporary).unwrap();
        std::fs::rename(&temporary, &localtime).unwrap();
        tokio::time::timeout(wait, super::localtime_changed(&mut inotify))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            super::read_timezone(&localtime).unwrap(),
            "Pacific/Honolulu"
        );

        std::fs::remove_dir_all(&directory).unwrap();
    }
}
