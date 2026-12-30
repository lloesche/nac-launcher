//! Table of vehicle signals and switches exposed through `SensorFramework`.

/// State of the vehicle's Stop and Start system (CAN `0x227`, `SORTIE_PUSH_STT`).
///
/// The CAN indicator lamp is inverted: `0` (lamp off) means Stop and Start is active (`On`),
/// `1` (lamp solid) means deactivated (`Off`), `2` (lamp blinking) means `Fault`, and `3` is
/// invalid (decoded as `None`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopStart {
    On,
    Off,
    Fault,
}

/// Desired state for a [`Switch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    On,
    Off,
}

impl Position {
    /// Short driver-facing label shown by the launcher once reached.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::On => "On",
            Self::Off => "Off",
        }
    }
}

/// Switches that [`crate::ensure`] can toggle via `SensorFramework`.
///
/// Only the switches in this enum can be written; the library has no general-purpose signal write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Switch {
    /// Stop and Start toggle button (CAN `0x1A9` byte 6 bit 7, `SensorFramework` id `39`).
    StopStart,
}

impl Switch {
    /// Every switch defined by the library, used by `--release` so no button stays held.
    pub(crate) const ALL: &'static [Switch] = &[Switch::StopStart];

    /// `SensorFramework` output signal id for this switch's momentary push button.
    pub(crate) fn button_signal_id(self) -> i32 {
        match self {
            Self::StopStart => 39,
        }
    }

    /// `SensorFramework` feedback signal id that reports the switch's current state.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn feedback_signal_id(self) -> i32 {
        match self {
            Self::StopStart => STOP_START.id,
        }
    }
}

/// Typed descriptor for one vehicle signal in the `SensorFramework` table.
///
/// `SensorFramework` pushes signals only when their value changes, so signals have no age limit.
#[derive(Clone, Copy, Debug)]
pub struct Signal<T> {
    pub(crate) id: i32,
    pub(crate) decode: fn(&[u8]) -> Option<T>,
    pub(crate) encode: fn(T) -> Vec<u8>,
}

impl<T> Signal<T> {
    /// Decodes raw `SensorFramework` payload bytes into a typed value, returning `None` if the
    /// bytes are malformed or represent an invalid sentinel.
    pub(crate) fn decode(&self, data: &[u8]) -> Option<T> {
        (self.decode)(data)
    }

    pub(crate) fn encode(&self, value: T) -> Vec<u8> {
        (self.encode)(value)
    }
}

/// Returns `true` when `data` decodes as a valid value for `id`.
pub(crate) fn is_valid(id: i32, data: &[u8]) -> bool {
    if id == STOP_START.id {
        STOP_START.decode(data).is_some()
    } else if id == IGNITION.id {
        IGNITION.decode(data).is_some()
    } else {
        !data.is_empty()
    }
}

fn decode_stop_start(data: &[u8]) -> Option<StopStart> {
    match *data.first()? {
        0 => Some(StopStart::On),
        1 => Some(StopStart::Off),
        2 => Some(StopStart::Fault),
        _ => None,
    }
}

fn encode_stop_start(val: StopStart) -> Vec<u8> {
    vec![match val {
        StopStart::On => 0,
        StopStart::Off => 1,
        StopStart::Fault => 2,
    }]
}

fn decode_ignition(data: &[u8]) -> Option<bool> {
    // CAN 0x0F6 ETAT_PRINCIP_SEV: 0 = Arret (off), 1 = Contact (on), 2 = DEM (cranking), 3 = invalid.
    match *data.first()? {
        0 => Some(false),
        1 | 2 => Some(true),
        _ => None,
    }
}

fn encode_ignition(on: bool) -> Vec<u8> {
    vec![u8::from(on)]
}

/// Stop and Start status lamp (CAN `0x227` byte 3 bits 3..2, `SensorFramework` id `521`).
/// Confirmed live on the emulated unit.
pub const STOP_START: Signal<StopStart> =
    Signal { id: 521, decode: decode_stop_start, encode: encode_stop_start };

/// Main ignition state (`ETAT_PRINCIP_SEV` on CAN `0x0F6` bits 3..4, `SensorFramework` id `334`).
///
/// Value `0` is ignition off; `1` (`Contact`) and `2` (`DEM`) are ignition on; `3` is invalid.
/// Never `0` while the car is on, so it also confirms that CAN messages are arriving.
pub const IGNITION: Signal<bool> =
    Signal { id: 334, decode: decode_ignition, encode: encode_ignition };
