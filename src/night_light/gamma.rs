// SPDX-License-Identifier: GPL-3.0-only

//! Applies color temperatures to every output through `wlr-gamma-control-unstable-v1`.
//!
//! Runs its own Wayland connection and event loop on a dedicated thread. The night
//! light task sends it the temperature to apply, or `None` to release the outputs,
//! which makes the compositor restore their default gamma.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::thread;

use calloop_wayland_source::WaylandSource;
use cctk::sctk::output::{OutputHandler, OutputState};
use cctk::sctk::registry::{ProvidesRegistryState, RegistryState};
use cctk::sctk::{self};
use cctk::wayland_client::backend::ObjectId;
use cctk::wayland_client::globals::{GlobalList, registry_queue_init};
use cctk::wayland_client::protocol::wl_output;
use cctk::wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
};

use super::color::gamma_ramp;

pub enum Cmd {
    /// Tint every output to this temperature in kelvin, or release them with `None`.
    Set(Option<u32>),
}

/// Starts the gamma thread. Never fails: without a Wayland connection or a compositor
/// that offers gamma control, commands are logged once and dropped.
pub fn run() -> calloop::channel::Sender<Cmd> {
    let (sender, channel) = calloop::channel::channel();
    let spawned = thread::Builder::new()
        .name("night-light-gamma".into())
        .spawn(move || {
            if let Err(err) = thread_main(channel) {
                log::warn!("Night light is unavailable: {err:#}");
            }
        });
    if let Err(err) = spawned {
        log::error!("Failed to start the night light thread: {err}");
    }
    sender
}

struct Control {
    output: wl_output::WlOutput,
    control: ZwlrGammaControlV1,
    /// Entries per channel, once the compositor has sent it.
    size: Option<u32>,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.control.destroy();
    }
}

struct AppData {
    registry_state: RegistryState,
    output_state: OutputState,
    manager: ZwlrGammaControlManagerV1,
    /// Active gamma controls, by output.
    controls: HashMap<ObjectId, Control>,
    /// Outputs whose gamma control failed. Not retried until night light is released.
    failed: HashMap<ObjectId, wl_output::WlOutput>,
    temperature: Option<u32>,
    running: bool,
}

impl AppData {
    fn set_temperature(&mut self, qh: &QueueHandle<Self>, temperature: Option<u32>) {
        self.temperature = temperature;
        if temperature.is_none() {
            self.controls.clear();
            self.failed.clear();
            return;
        }

        let outputs: Vec<_> = self.output_state.outputs().collect();
        for output in outputs {
            self.ensure_control(qh, output);
        }
        self.apply_all();
    }

    fn ensure_control(&mut self, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        let id = output.id();
        if self.controls.contains_key(&id) || self.failed.contains_key(&id) {
            return;
        }
        let control = self.manager.get_gamma_control(&output, qh, output.id());
        self.controls.insert(
            id,
            Control {
                output,
                control,
                size: None,
            },
        );
    }

    fn apply_all(&mut self) {
        let Some(temperature) = self.temperature else {
            return;
        };
        for control in self.controls.values() {
            apply(control, temperature);
        }
    }
}

fn apply(control: &Control, temperature: u32) {
    let Some(size) = control.size.filter(|size| *size > 0) else {
        return;
    };
    let ramp = gamma_ramp(temperature, size as usize);
    match ramp_file(&ramp) {
        Ok(file) => control.control.set_gamma(file.as_fd()),
        Err(err) => log::error!("Failed to write the night light gamma ramp: {err}"),
    }
}

/// Writes the ramp to an anonymous memory file positioned at its start.
fn ramp_file(ramp: &[u16]) -> std::io::Result<File> {
    let fd = rustix::fs::memfd_create("cosmic-night-light", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut file = File::from(fd);
    let bytes: Vec<u8> = ramp.iter().flat_map(|v| v.to_ne_bytes()).collect();
    file.write_all(&bytes)?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

fn bind_manager(
    globals: &GlobalList,
    qh: &QueueHandle<AppData>,
) -> anyhow::Result<ZwlrGammaControlManagerV1> {
    globals
        .bind::<ZwlrGammaControlManagerV1, _, _>(qh, 1..=1, ())
        .map_err(|err| anyhow::anyhow!("the compositor does not offer gamma control ({err})"))
}

fn thread_main(channel: calloop::channel::Channel<Cmd>) -> anyhow::Result<()> {
    let conn = Connection::connect_to_env()?;
    let (globals, event_queue) = registry_queue_init(&conn)?;
    let qh: QueueHandle<AppData> = event_queue.handle();
    let registry_state = RegistryState::new(&globals);
    let output_state = OutputState::new(&globals, &qh);
    let manager = bind_manager(&globals, &qh)?;

    let mut event_loop = calloop::EventLoop::<AppData>::try_new()?;
    WaylandSource::new(conn, event_queue)
        .insert(event_loop.handle())
        .map_err(|err| anyhow::anyhow!("failed to watch the Wayland connection: {err}"))?;
    let cmd_qh = qh.clone();
    event_loop
        .handle()
        .insert_source(channel, move |event, _, app_data| match event {
            calloop::channel::Event::Msg(Cmd::Set(temperature)) => {
                app_data.set_temperature(&cmd_qh, temperature);
            }
            calloop::channel::Event::Closed => app_data.running = false,
        })
        .map_err(|err| anyhow::anyhow!("failed to watch night light commands: {err}"))?;

    let mut app_data = AppData {
        registry_state,
        output_state,
        manager,
        controls: HashMap::new(),
        failed: HashMap::new(),
        temperature: None,
        running: true,
    };

    while app_data.running {
        event_loop.dispatch(None, &mut app_data)?;
    }
    Ok(())
}

impl ProvidesRegistryState for AppData {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }

    sctk::registry_handlers![OutputState];
}

impl OutputHandler for AppData {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(&mut self, _: &Connection, qh: &QueueHandle<Self>, output: wl_output::WlOutput) {
        if self.temperature.is_some() {
            self.ensure_control(qh, output);
        }
    }

    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}

    fn output_destroyed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        output: wl_output::WlOutput,
    ) {
        let id = output.id();
        self.controls.remove(&id);
        self.failed.remove(&id);
    }
}

impl Dispatch<ZwlrGammaControlManagerV1, ()> for AppData {
    fn event(
        _: &mut Self,
        _: &ZwlrGammaControlManagerV1,
        _: <ZwlrGammaControlManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwlrGammaControlV1, ObjectId> for AppData {
    fn event(
        state: &mut Self,
        _: &ZwlrGammaControlV1,
        event: zwlr_gamma_control_v1::Event,
        output_id: &ObjectId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_gamma_control_v1::Event::GammaSize { size } => {
                if let Some(control) = state.controls.get_mut(output_id) {
                    control.size = Some(size);
                    if let Some(temperature) = state.temperature {
                        apply(control, temperature);
                    }
                }
            }
            zwlr_gamma_control_v1::Event::Failed => {
                if let Some(control) = state.controls.remove(output_id) {
                    log::warn!(
                        "Night light cannot set the gamma of output {}; another program may be using it",
                        control.output.id()
                    );
                    state
                        .failed
                        .insert(output_id.clone(), control.output.clone());
                }
            }
            _ => {}
        }
    }
}

sctk::delegate_output!(AppData);
sctk::delegate_registry!(AppData);
