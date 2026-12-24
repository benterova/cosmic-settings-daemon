// SPDX-License-Identifier: GPL-3.0-only

//! Sets the transform of the built-in display through `wlr-output-management-unstable-v1`, the
//! protocol that cosmic-randr uses.
//!
//! Runs its own Wayland connection and event loop on a dedicated thread. Only the transform is
//! sent, so the compositor keeps the mode, scale and position.

use std::collections::HashMap;
use std::thread;

use calloop_wayland_source::WaylandSource;
use cctk::wayland_client::backend::ObjectId;
use cctk::wayland_client::globals::{GlobalListContents, registry_queue_init};
use cctk::wayland_client::protocol::wl_output::Transform;
use cctk::wayland_client::protocol::wl_registry::{self, WlRegistry};
use cctk::wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::ZwlrOutputModeV1,
};

/// Names the output to turn instead of the built-in one, for tests in a nested compositor
const OUTPUT_ENV: &str = "COSMIC_ROTATE_OUTPUT";

pub enum Cmd {
    /// Set the transform of the built-in display
    Rotate(Transform),
}

/// Starts the output thread. The receiver tells whether a built-in display is in use, and closes
/// when the compositor does not offer output management.
pub fn run() -> (calloop::channel::Sender<Cmd>, UnboundedReceiver<bool>) {
    let (sender, channel) = calloop::channel::channel();
    let (internal_tx, internal_rx) = unbounded_channel();
    let spawned = thread::Builder::new()
        .name("rotation-output".into())
        .spawn(move || {
            if let Err(err) = thread_main(channel, internal_tx) {
                log::warn!("Automatic rotation is unavailable: {err:#}");
            }
        });
    if let Err(err) = spawned {
        log::error!("Failed to start the rotation thread: {err}");
    }
    (sender, internal_rx)
}

/// The same names that cosmic-comp takes for built-in displays
fn is_internal(name: &str) -> bool {
    match std::env::var(OUTPUT_ENV) {
        Ok(output) => name == output,
        Err(_) => ["eDP-", "LVDS-", "DSI-"]
            .iter()
            .any(|prefix| name.starts_with(prefix)),
    }
}

struct Head {
    head: ZwlrOutputHeadV1,
    name: String,
    enabled: bool,
    transform: Option<Transform>,
}

struct AppData {
    manager: ZwlrOutputManagerV1,
    heads: HashMap<ObjectId, Head>,
    /// Serial of the last complete state
    serial: Option<u32>,
    /// Transform still to be set
    wanted: Option<Transform>,
    /// Serial and transform of a configuration that was not answered yet
    pending: Option<(u32, Transform)>,
    /// Last transform of the built-in display that the speakers were set for
    heard: Option<Transform>,
    speakers: std::sync::mpsc::Sender<Transform>,
    internal: bool,
    internal_tx: UnboundedSender<bool>,
    running: bool,
}

impl AppData {
    fn apply(&mut self, qh: &QueueHandle<Self>) {
        let (Some(serial), Some(wanted), None) = (self.serial, self.wanted, self.pending) else {
            return;
        };
        let Some((internal, head)) = self
            .heads
            .iter()
            .find(|(_, head)| head.enabled && is_internal(&head.name))
        else {
            self.wanted = None;
            return;
        };
        if head.transform == Some(wanted) {
            self.wanted = None;
            return;
        }

        log::info!("Turning {} to {wanted:?}", head.name);
        let configuration = self.manager.create_configuration(serial, qh, ());
        // The protocol wants every head in the configuration. A head that mirrors another one
        // looks disabled here and stops mirroring; telling them apart needs the cosmic extension.
        for (id, head) in &self.heads {
            if head.enabled {
                let config = configuration.enable_head(&head.head, qh, ());
                if id == internal {
                    config.set_transform(wanted);
                }
            } else {
                configuration.disable_head(&head.head);
            }
        }
        configuration.apply();
        self.pending = Some((serial, wanted));
    }
}

fn thread_main(
    channel: calloop::channel::Channel<Cmd>,
    internal_tx: UnboundedSender<bool>,
) -> anyhow::Result<()> {
    let conn = Connection::connect_to_env()?;
    let (globals, event_queue) = registry_queue_init::<AppData>(&conn)?;
    let qh = event_queue.handle();
    let manager = globals
        .bind::<ZwlrOutputManagerV1, _, _>(&qh, 1..=4, ())
        .map_err(|err| {
            anyhow::anyhow!("the compositor does not offer output management ({err})")
        })?;

    let mut event_loop = calloop::EventLoop::<AppData>::try_new()?;
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|err| anyhow::anyhow!("failed to watch the Wayland connection: {err}"))?;
    event_loop
        .handle()
        .insert_source(channel, move |event, _, app_data| match event {
            calloop::channel::Event::Msg(Cmd::Rotate(transform)) => {
                app_data.wanted = Some(transform);
                app_data.apply(&qh);
            }
            calloop::channel::Event::Closed => app_data.running = false,
        })
        .map_err(|err| anyhow::anyhow!("failed to watch rotation commands: {err}"))?;

    let mut app_data = AppData {
        manager,
        heads: HashMap::new(),
        serial: None,
        wanted: None,
        pending: None,
        heard: None,
        speakers: super::speakers::run(),
        internal: false,
        internal_tx,
        running: true,
    };
    while app_data.running {
        event_loop.dispatch(None, &mut app_data)?;
    }
    Ok(())
}

impl Dispatch<ZwlrOutputManagerV1, ()> for AppData {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => {
                state.heads.insert(
                    head.id(),
                    Head {
                        head,
                        name: String::new(),
                        enabled: false,
                        transform: None,
                    },
                );
            }
            zwlr_output_manager_v1::Event::Done { serial } => {
                state.serial = Some(serial);
                let internal = state
                    .heads
                    .values()
                    .any(|head| head.enabled && is_internal(&head.name));
                if internal != state.internal {
                    state.internal = internal;
                    _ = state.internal_tx.send(internal);
                }
                let transform = state
                    .heads
                    .values()
                    .find(|head| head.enabled && is_internal(&head.name))
                    .and_then(|head| head.transform);
                if transform.is_some() && transform != state.heard {
                    state.heard = transform;
                    _ = transform.map(|transform| state.speakers.send(transform));
                }
                state.apply(qh);
            }
            zwlr_output_manager_v1::Event::Finished => state.running = false,
            _ => {}
        }
    }

    event_created_child!(AppData, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for AppData {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(head) = state.heads.get_mut(&proxy.id()) else {
            return;
        };
        match event {
            zwlr_output_head_v1::Event::Name { name } => head.name = name,
            zwlr_output_head_v1::Event::Enabled { enabled } => head.enabled = enabled != 0,
            zwlr_output_head_v1::Event::Transform {
                transform: WEnum::Value(transform),
            } => head.transform = Some(transform),
            zwlr_output_head_v1::Event::Finished => {
                state.heads.remove(&proxy.id());
                if proxy.version() >= 3 {
                    proxy.release();
                }
            }
            _ => {}
        }
    }

    event_created_child!(AppData, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for AppData {
    fn event(
        state: &mut Self,
        proxy: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        proxy.destroy();
        let Some((serial, transform)) = state.pending.take() else {
            return;
        };
        match event {
            zwlr_output_configuration_v1::Event::Cancelled => {
                // The outputs changed in between. Try again with their new state.
                state.serial.take_if(|current| *current == serial);
            }
            event => {
                if matches!(event, zwlr_output_configuration_v1::Event::Failed) {
                    log::warn!("The compositor refused to turn the display");
                }
                // Another orientation may have come in while this one was applied
                state.wanted.take_if(|wanted| *wanted == transform);
            }
        }
        state.apply(qh);
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for AppData {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(AppData: ignore ZwlrOutputModeV1);
delegate_noop!(AppData: ignore ZwlrOutputConfigurationHeadV1);
