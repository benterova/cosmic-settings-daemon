// SPDX-License-Identifier: GPL-3.0-only

//! Gives the four built-in speakers the right signals for the way the device is held.
//!
//! The filter chain `tablet_speakers` (51-tablet-speakers-tuned.conf) has a left and a right gain
//! and a treble shelf for each speaker. This sets them through `pw-cli`. Without that filter
//! chain, or without `pw-cli`, nothing happens.
//!
//! Why upright needs more than swapped channels: one speaker of each side is then at the top and
//! one at the bottom, 26 cm apart. Seen from 15 degrees above the middle their paths differ by
//! 6 cm, so they cancel each other around 2.7 kHz. Only the upper two therefore play treble, and
//! "pres" makes up for the missing two. Left and right are half as far apart as in landscape,
//! which "wide" balances by lifting the difference between the channels by 3 dB.

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

use cctk::wayland_client::protocol::wl_output::Transform;

const NODE: &str = "tablet_speakers.output";
/// PipeWire may start after this service
const RETRY: Duration = Duration::from_secs(3);
const ATTEMPTS: u32 = 20;
/// A jump in the gains would click
const STEPS: u8 = 8;
const STEP: Duration = Duration::from_millis(20);

/// How much of left and right each speaker plays, and the treble. The speakers as seen in
/// landscape with the front camera up (transform 90): left top, left bottom, right top, right
/// bottom.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mix {
    left: [f32; 4],
    treble: [f32; 4],
    side: f32,
    presence: f32,
}

const LANDSCAPE: Mix = Mix {
    left: [1.0, 1.0, 0.0, 0.0],
    treble: [0.0; 4],
    side: 0.0,
    presence: 0.0,
};

impl Mix {
    fn new(transform: Transform) -> Self {
        const LOW: f32 = -14.0;
        let upright = Mix {
            side: 0.2,
            presence: 3.5,
            ..LANDSCAPE
        };
        match transform {
            Transform::_270 | Transform::Flipped270 => Mix {
                left: [0.0, 0.0, 1.0, 1.0],
                ..LANDSCAPE
            },
            Transform::_180 | Transform::Flipped180 => Mix {
                left: [0.0, 1.0, 0.0, 1.0],
                treble: [0.0, 0.0, LOW, LOW],
                ..upright
            },
            Transform::Normal | Transform::Flipped => Mix {
                left: [1.0, 0.0, 1.0, 0.0],
                treble: [LOW, LOW, 0.0, 0.0],
                ..upright
            },
            _ => LANDSCAPE,
        }
    }

    fn between(self, to: Self, part: f32) -> Self {
        let mix = |a: f32, b: f32| a + (b - a) * part;
        Mix {
            left: std::array::from_fn(|i| mix(self.left[i], to.left[i])),
            treble: std::array::from_fn(|i| mix(self.treble[i], to.treble[i])),
            side: mix(self.side, to.side),
            presence: mix(self.presence, to.presence),
        }
    }

    fn command(&self) -> String {
        let mut line = format!("set-param {NODE} Props {{ params = [");
        for side in ["L", "R"] {
            _ = write!(
                line,
                " \"wide{side}:Gain 1\" {:.3} \"wide{side}:Gain 2\" {:.3} \"pres{side}:Gain\" {:.2}",
                1.0 + self.side,
                -self.side,
                self.presence
            );
        }
        for (i, (left, treble)) in self.left.iter().zip(self.treble).enumerate() {
            _ = write!(
                line,
                " \"m{i}:Gain 1\" {left:.3} \"m{i}:Gain 2\" {:.3} \"s{i}:Gain\" {treble:.2}",
                1.0 - left
            );
        }
        line.push_str(" ] }\n");
        line
    }
}

/// Starts the thread that sets the speakers for each transform it is sent.
pub fn run() -> Sender<Transform> {
    let (sender, receiver) = channel();
    let spawned = thread::Builder::new()
        .name("rotation-speakers".into())
        .spawn(move || thread_main(&receiver));
    if let Err(err) = spawned {
        log::error!("Failed to start the speaker thread: {err}");
    }
    sender
}

fn thread_main(receiver: &Receiver<Transform>) {
    let mut now = LANDSCAPE;
    while let Ok(mut transform) = receiver.recv() {
        let mut attempts = 0;
        loop {
            while let Ok(newer) = receiver.try_recv() {
                transform = newer;
            }
            let wanted = Mix::new(transform);
            match set(now, wanted) {
                Ok(true) => {
                    now = wanted;
                    break;
                }
                Ok(false) => {}
                Err(err) => {
                    log::info!("Cannot set the speakers: {err}");
                    break;
                }
            }
            attempts += 1;
            if attempts == ATTEMPTS {
                log::info!("No tuned speakers to set");
                break;
            }
            match receiver.recv_timeout(RETRY) {
                Ok(newer) => transform = newer,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

/// Returns false when the filter chain is not there.
fn set(from: Mix, to: Mix) -> std::io::Result<bool> {
    let mut child = Command::new("pw-cli")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // It knows the nodes only after a moment
        thread::sleep(Duration::from_millis(250));
        for step in 1..=STEPS {
            let part = f32::from(step) / f32::from(STEPS);
            // An error here means that it ended early, for example without PipeWire
            if stdin
                .write_all(from.between(to, part).command().as_bytes())
                .is_err()
            {
                break;
            }
            thread::sleep(STEP);
        }
        _ = stdin.write_all(b"quit\n");
    }
    let output = child.wait_with_output()?;
    let unknown = |text: &[u8]| String::from_utf8_lossy(text).contains("unknown global");
    Ok(output.status.success() && !unknown(&output.stdout) && !unknown(&output.stderr))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: [Transform; 4] = [
        Transform::_90,
        Transform::_180,
        Transform::_270,
        Transform::Normal,
    ];

    /// Where the speakers are, x to the right and y up, in landscape with the camera up
    const PLACES: [(f32, f32); 4] = [(-1.3, 0.6), (-1.3, -0.6), (1.3, 0.6), (1.3, -0.6)];

    /// Quarter turns to the right that lead from landscape to each entry of `ALL`
    fn place(speaker: usize, turns: usize) -> (f32, f32) {
        (0..turns).fold(PLACES[speaker], |(x, y), _| (y, -x))
    }

    #[test]
    fn left_is_left_and_treble_is_up() {
        for (turns, transform) in ALL.into_iter().enumerate() {
            let mix = Mix::new(transform);
            for speaker in 0..4 {
                let (x, y) = place(speaker, turns);
                assert_eq!(mix.left[speaker] == 1.0, x < 0.0, "{transform:?} {speaker}");
                let low = turns % 2 == 1 && y < 0.0;
                assert_eq!(mix.treble[speaker] < 0.0, low, "{transform:?} {speaker}");
            }
        }
    }

    #[test]
    fn landscape_is_neutral() {
        assert_eq!(Mix::new(Transform::_90), LANDSCAPE);
        assert!(LANDSCAPE.command().contains("\"wideL:Gain 1\" 1.000 \"wideL:Gain 2\" -0.000"));
    }

    #[test]
    fn the_last_step_is_the_wanted_mix() {
        let to = Mix::new(Transform::Normal);
        assert_eq!(LANDSCAPE.between(to, 1.0), to);
        assert_eq!(LANDSCAPE.between(to, 0.0), LANDSCAPE);
    }
}
