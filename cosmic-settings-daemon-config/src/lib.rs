use cosmic_config::cosmic_config_derive::CosmicConfigEntry;
use cosmic_config::{Config, CosmicConfigEntry};
use serde::{Deserialize, Serialize};

#[cfg(feature = "greeter")]
pub mod greeter;

pub const NAME: &str = "com.system76.CosmicSettingsDaemon";

/// Config structure for settings managed by the daemon
#[derive(Default, Debug, Deserialize, Serialize, Clone, CosmicConfigEntry)]
#[version = 1]
#[serde(deny_unknown_fields)]
pub struct CosmicSettingsDaemonConfig {
    pub mono_sound: bool,
}

/// Config structure for settings managed by the daemon
#[derive(Default, Debug, Deserialize, Serialize, Clone, CosmicConfigEntry)]
#[version = 1]
#[serde(deny_unknown_fields)]
pub struct CosmicSettingsDaemonState {
    /// the sink that the virtual mono sink is attached to
    pub default_sink_name: String,
}

impl CosmicSettingsDaemonConfig {
    pub fn config() -> Result<Config, cosmic_config::Error> {
        Config::new(NAME, Self::VERSION)
    }
}

impl CosmicSettingsDaemonState {
    pub fn config() -> Result<Config, cosmic_config::Error> {
        Config::new_state(NAME, Self::VERSION)
    }
}

/// Config ID for the night light settings.
pub const NIGHT_LIGHT_NAME: &str = "com.system76.CosmicSettings.NightLight";

/// Warmest supported night light color temperature, in kelvin.
pub const NIGHT_LIGHT_MIN_TEMPERATURE: u32 = 1000;
/// Neutral color temperature, in kelvin. The display is not tinted at this value.
pub const NIGHT_LIGHT_MAX_TEMPERATURE: u32 = 6500;
/// Default night light color temperature, in kelvin.
pub const NIGHT_LIGHT_DEFAULT_TEMPERATURE: u32 = 4000;

/// When night light tints the display.
#[derive(Debug, Default, Deserialize, Serialize, Clone, Copy, PartialEq, Eq)]
pub enum NightLightSchedule {
    /// From local sunset to sunrise, located from the system timezone.
    #[default]
    SunsetToSunrise,
    /// Between two local times, as `(hour, minute)`. The span wraps past midnight
    /// when `start` is later than `end`.
    Custom { start: (u8, u8), end: (u8, u8) },
    /// At all times while enabled.
    AlwaysOn,
}

/// Night light settings, written by COSMIC Settings and applied by the settings daemon.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, CosmicConfigEntry)]
#[version = 1]
#[serde(deny_unknown_fields)]
pub struct NightLight {
    /// Whether night light is enabled.
    pub enabled: bool,
    /// Color temperature to apply while active, in kelvin.
    pub temperature: u32,
    /// When night light is active.
    pub schedule: NightLightSchedule,
}

impl Default for NightLight {
    fn default() -> Self {
        Self {
            enabled: false,
            temperature: NIGHT_LIGHT_DEFAULT_TEMPERATURE,
            schedule: NightLightSchedule::default(),
        }
    }
}

impl NightLight {
    pub fn config() -> Result<Config, cosmic_config::Error> {
        Config::new(NIGHT_LIGHT_NAME, Self::VERSION)
    }

    /// The configured temperature, clamped to the supported range.
    pub fn clamped_temperature(&self) -> u32 {
        self.temperature
            .clamp(NIGHT_LIGHT_MIN_TEMPERATURE, NIGHT_LIGHT_MAX_TEMPERATURE)
    }
}

/// Config ID for the settings of the tablet edition, shared with its shade.
pub const TABLET_NAME: &str = "io.github.cosmic_ext.Tablet";

/// Settings for tablets that the settings daemon applies.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, CosmicConfigEntry)]
#[version = 1]
pub struct Tablet {
    /// Turn the built-in display with the device.
    pub auto_rotate: bool,
    /// Keep the display as it is, whatever the sensor says.
    pub rotation_lock: bool,
    /// Degrees to add to the sensor's direction, in quarter turns, when the display is off by the
    /// same angle in every orientation.
    pub rotation_offset: u16,
    /// Swap clockwise and counterclockwise, when only the two sideways orientations are wrong.
    pub rotation_invert: bool,
    /// Behave like a desktop computer: floating windows with buttons, a dock, and a keyboard on
    /// the screen only on request.
    pub desktop_mode: bool,
    /// Turn desktop mode on when a keyboard and a pointer are attached, and off when one of them is
    /// removed. In between, a change by hand stays.
    pub auto_desktop_mode: bool,
}

impl Default for Tablet {
    fn default() -> Self {
        Self {
            auto_rotate: false,
            rotation_lock: false,
            rotation_offset: 0,
            rotation_invert: false,
            desktop_mode: false,
            auto_desktop_mode: true,
        }
    }
}

impl Tablet {
    pub fn config() -> Result<Config, cosmic_config::Error> {
        Config::new(TABLET_NAME, Self::VERSION)
    }
}
