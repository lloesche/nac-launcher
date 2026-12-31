//! Table of vehicle signals and switches exposed through `SensorFramework` and the onboard
//! accelerometer.
//!
//! Each signal documents its hardware/CAN source and whether its meaning has been confirmed in a
//! real car or only read from the firmware.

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

/// Engaged transmission gear (CAN `0x128` bits 8..11, `SensorFramework` id `379`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gear {
    /// Park (`P`).
    Park,
    /// Reverse (`R`).
    Reverse,
    /// Neutral (`N`).
    Neutral,
    /// Automatic drive (`D`), with the engaged forward ratio (`1..=6`) when known.
    Drive(Option<u8>),
    /// Manual selector mode (`M1`..`M6`).
    Manual(u8),
}

/// Desired state for a [`Switch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    On,
    Off,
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
            Self::StopStart => STOP_START_ID,
        }
    }
}

/// Explicit source identity for every signal stored in [`crate::Car`].
///
/// Keeping `SensorFramework` CAN IDs separate from local accelerometer axes ensures accelerometer
/// signals can never leak into `SensorFramework` `registerFor` / `getSignals` calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SignalKey {
    /// A signal from `SensorFramework` identified by its integer `ESignalId`.
    Sensor(i32),
    /// Longitudinal acceleration from `/dev/i2c-0` `0x18`.
    ForwardG,
    /// Lateral acceleration from `/dev/i2c-0` `0x18`.
    SidewaysG,
}

/// Decoded, allocation-free signal value stored inside [`crate::Car`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum SignalValue {
    F32(f32),
    Bool(bool),
    U8(u8),
    StopStart(StopStart),
    Gear(Gear),
}

/// Internal conversion trait for the five value types stored in [`SignalValue`].
pub(crate) trait ValueType: Copy {
    fn extract(v: SignalValue) -> Option<Self>;
    fn wrap(self) -> Option<SignalValue>;
}

impl ValueType for f32 {
    fn extract(v: SignalValue) -> Option<Self> {
        match v {
            SignalValue::F32(x) => Some(x),
            _ => None,
        }
    }
    fn wrap(self) -> Option<SignalValue> {
        self.is_finite().then_some(SignalValue::F32(self))
    }
}

impl ValueType for bool {
    fn extract(v: SignalValue) -> Option<Self> {
        match v {
            SignalValue::Bool(b) => Some(b),
            _ => None,
        }
    }
    fn wrap(self) -> Option<SignalValue> {
        Some(SignalValue::Bool(self))
    }
}

impl ValueType for u8 {
    fn extract(v: SignalValue) -> Option<Self> {
        match v {
            SignalValue::U8(b) => Some(b),
            _ => None,
        }
    }
    fn wrap(self) -> Option<SignalValue> {
        Some(SignalValue::U8(self))
    }
}

impl ValueType for StopStart {
    fn extract(v: SignalValue) -> Option<Self> {
        match v {
            SignalValue::StopStart(s) => Some(s),
            _ => None,
        }
    }
    fn wrap(self) -> Option<SignalValue> {
        Some(SignalValue::StopStart(self))
    }
}

impl ValueType for Gear {
    fn extract(v: SignalValue) -> Option<Self> {
        match v {
            SignalValue::Gear(g) => Some(g),
            _ => None,
        }
    }
    fn wrap(self) -> Option<SignalValue> {
        Some(SignalValue::Gear(self))
    }
}

/// Companion CAN validity or inhibit bit that marks a signal unknown when active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ValidityGate {
    /// `SensorFramework` `ESignalId` of the 1-bit validity/inhibit signal.
    pub id: i32,
    /// Boolean value of that bit that marks the gated signal invalid (`false` for an active-high
    /// "valid" flag like speed valid `294`; `true` for an active-high "inhibit" flag like `593`).
    pub invalid_when: bool,
}

/// Typed descriptor for one vehicle signal.
///
/// `SensorFramework` pushes CAN signals only when their value changes, so signals have no age
/// limit.
#[derive(Clone, Copy, Debug)]
pub struct Signal<T> {
    pub(crate) key: SignalKey,
    pub(crate) bit: u32,
    pub(crate) extract: fn(SignalValue) -> Option<T>,
    pub(crate) wrap: fn(T) -> Option<SignalValue>,
}

const fn sensor_signal<T: ValueType>(id: i32, bit: u32) -> Signal<T> {
    Signal { key: SignalKey::Sensor(id), bit, extract: T::extract, wrap: T::wrap }
}

const fn local_signal<T: ValueType>(key: SignalKey, bit: u32) -> Signal<T> {
    Signal { key, bit, extract: T::extract, wrap: T::wrap }
}

impl<T> Signal<T> {
    /// Returns the `SensorFramework` `ESignalId` for CAN signals.
    #[cfg(test)]
    pub(crate) const fn sensor_id(&self) -> Option<i32> {
        match self.key {
            SignalKey::Sensor(id) => Some(id),
            SignalKey::ForwardG | SignalKey::SidewaysG => None,
        }
    }
}

struct SensorEntry {
    id: i32,
    bit: u32,
    decode: fn(&[u8]) -> Option<SignalValue>,
    gate: Option<ValidityGate>,
}

const SPEED_VALID_GATE: ValidityGate = ValidityGate { id: 294, invalid_when: false };
const CONSO_INHIBIT_GATE: ValidityGate = ValidityGate { id: 593, invalid_when: true };
const RANGE_INHIBIT_GATE: ValidityGate = ValidityGate { id: 594, invalid_when: true };

/// Defines every `SensorFramework` signal in one table so IDs, subscription bits, decoders, and
/// companion validity/inhibit gates cannot drift out of sync.
macro_rules! sensor_signals {
    (
        $(
            $(#[$meta:meta])*
            $vis:vis $name:ident ($id_const:ident = $id:literal, bit $bit:literal, gate $gate:expr):
                $ty:ty => $decode:expr;
        )*
    ) => {
        $(
            #[allow(dead_code)]
            pub(crate) const $id_const: i32 = $id;
            $(#[$meta])*
            #[allow(dead_code)]
            $vis const $name: Signal<$ty> = sensor_signal($id, 1u32 << $bit);
        )*

        const SENSOR_TABLE: &[SensorEntry] = &[
            $(
                SensorEntry {
                    id: $id,
                    bit: 1u32 << $bit,
                    decode: $decode,
                    gate: $gate,
                },
            )*
        ];
    };
}

sensor_signals! {
    /// Stop and Start status lamp (CAN `0x227` byte 3 bits 3..2, `SensorFramework` id `521`).
    ///
    /// **Source:** CAN `0x227` (`SORTIE_PUSH_STT`).
    /// **Status:** Read from the firmware; not yet confirmed in a car.
    pub STOP_START (STOP_START_ID = 521, bit 0, gate None): StopStart => decode_stop_start;

    /// Main ignition state (`ETAT_PRINCIP_SEV` on CAN `0x0F6` bits 3..4, `SensorFramework` id `334`).
    ///
    /// Value `0` is ignition off; `1` (`Contact`) and `2` (`DEM`) are ignition on; `3` is invalid.
    /// Never `0` while the car is on, so it also confirms that CAN messages are arriving.
    ///
    /// **Source:** CAN `0x0F6` (`ETAT_PRINCIP_SEV`).
    /// **Status:** Read from the firmware; not yet confirmed in a car.
    pub IGNITION (IGNITION_ID = 334, bit 1, gate None): bool => decode_ignition;

    /// Vehicle speed in km/h (`0.01 km/h/LSB`, `0xFFFF` invalid; gated by `0x0B6` valid bit `294`).
    ///
    /// **Source:** CAN `0x0B6` (`IS_DAT_CMM_0B6`, bits 16..31), `SensorFramework` id `293` (`0x125`).
    /// **Status:** Read from the firmware (`SensorFramework`, `libVehicleDataPlugin.so`); not yet
    /// confirmed in a car.
    pub SPEED_KMH (SPEED_KMH_ID = 293, bit 2, gate Some(SPEED_VALID_GATE)): f32 => decode_speed_kmh;

    /// Engine speed in revolutions per minute (`0.125 rpm/LSB`, `0xFFFF` invalid).
    ///
    /// **Source:** CAN `0x0B6` (`IS_DAT_CMM_0B6`, bits 0..15), `SensorFramework` id `291` (`0x123`).
    /// **Status:** Bit layout read from the firmware; scaling (`0.125 rpm/LSB`) is standard PSA
    /// AEE2010 and not yet confirmed in a car.
    pub ENGINE_RPM (ENGINE_RPM_ID = 291, bit 3, gate None): f32 => decode_engine_rpm;

    /// Engaged transmission gear (`P`, `R`, `N`, `D1`..`D6`, `M1`..`M6`).
    ///
    /// **Source:** CAN `0x128` (bits 8..11), `SensorFramework` id `379` (`0x17b`).
    /// **Status:** Bit layout read from the firmware; exact enum mapping is not yet confirmed in
    /// a car.
    pub GEAR (GEAR_ID = 379, bit 4, gate None): Gear => decode_gear;

    /// Accelerator pedal position in percent (`0.0..=100.0`, `0.5 %/LSB`, `> 200` invalid).
    ///
    /// **Source:** CAN `0x0B6` (`IS_DAT_CMM_0B6`, bits 48..55), `SensorFramework` id `292` (`0x124`).
    /// **Status:** Bit layout read from the firmware; scaling (`0.5 %/LSB`) is standard PSA
    /// AEE2010 and not yet confirmed in a car.
    pub ACCELERATOR_PERCENT (ACCELERATOR_PERCENT_ID = 292, bit 5, gate None):
        f32 => decode_accelerator_percent;

    /// Instantaneous fuel consumption in L/100 km (`0.1 L/100 km/LSB`, valid `0.0..=30.0`; gated
    /// by `0x221` consumption inhibit bit `593`).
    ///
    /// Unknown (`None`) below ~30 km/h when the car sends `0xFFFF` or while inhibited.
    ///
    /// **Source:** CAN `0x221` (bits 8..23), `SensorFramework` id `595` (`0x253`).
    /// **Status:** Read from the firmware (`DriveApplication`, `libVehicleDataPlugin.so`); not yet
    /// confirmed in a car.
    pub CONSUMPTION_L_PER_100KM (CONSUMPTION_ID = 595, bit 6, gate Some(CONSO_INHIBIT_GATE)):
        f32 => decode_consumption_tenths;

    /// Estimated remaining fuel range in km (`1 km/LSB`, valid `0..=2000`; gated by `0x221` range
    /// inhibit bit `594`).
    ///
    /// **Source:** CAN `0x221` (bits 24..39), `SensorFramework` id `596` (`0x254`).
    /// **Status:** Read from the firmware (`DriveApplication`, `libVehicleDataPlugin.so`); not yet
    /// confirmed in a car.
    pub RANGE_KM (RANGE_KM_ID = 596, bit 7, gate Some(RANGE_INHIBIT_GATE)): f32 => decode_range_km;

    /// Average fuel consumption of Trip 1 in L/100 km (`0.1 L/100 km/LSB`, valid `0.0..=30.0`;
    /// gated by `0x221` consumption inhibit bit `593`).
    ///
    /// **Source:** CAN `0x2A1` (bits 24..39), `SensorFramework` id `651` (`0x28b`).
    /// **Status:** Read from the firmware (`DriveApplication`, `libVehicleDataPlugin.so`); not yet
    /// confirmed in a car.
    pub TRIP_CONSUMPTION_L_PER_100KM (TRIP_CONSUMPTION_ID = 651, bit 8, gate Some(CONSO_INHIBIT_GATE)):
        f32 => decode_consumption_tenths;

    /// Instrument cluster requested top-screen display mode (CAN `0x2D7`, `SensorFramework` id `617`).
    ///
    /// `0` = NoVideo, `1` = FullScreen, `2` = PopUp, `3` = Window.
    pub(crate) CLUSTER_DISPLAY_MODE (CLUSTER_DISPLAY_MODE_ID = 617, bit 11, gate None):
        u8 => decode_u8;

    /// Speed valid flag (`0x0B6` bit 56, `SensorFramework` id `294`): `1` = valid, `0` = invalid.
    pub(crate) SPEED_VALID (SPEED_VALID_ID = 294, bit 12, gate None): bool => decode_bit_flag;

    /// Fuel consumption inhibit flag (`0x221` bit 0, `SensorFramework` id `593`): `1` = inhibited.
    pub(crate) CONSO_INHIBIT (CONSO_INHIBIT_ID = 593, bit 13, gate None): bool => decode_bit_flag;

    /// Remaining range inhibit flag (`0x221` bit 1, `SensorFramework` id `594`): `1` = inhibited.
    pub(crate) RANGE_INHIBIT (RANGE_INHIBIT_ID = 594, bit 14, gate None): bool => decode_bit_flag;

    /// Parking brake engaged (`0x128` bit 30, `SensorFramework` id `384`): `true` = engaged.
    ///
    /// **Source:** CAN `0x128` (bit 30), `SensorFramework` id `384` (`0x180`).
    /// **Status:** Read from the firmware; pending real-car confirmation.
    pub PARKING_BRAKE (PARKING_BRAKE_ID = 384, bit 15, gate None): bool => decode_bit_flag;
}

/// Longitudinal acceleration in standard gravities (`g`); positive accelerating forward, negative
/// braking. Road slopes count: a hill adds a component of gravity along the car's axes.
///
/// Always produced in pairs with [`SIDEWAYS_G`] from the same accelerometer sample, so an app may
/// `zip` their [`crate::Car::arrivals`]. Unknown until the car has stood still for two seconds so
/// the sensor's gravity axis can be calibrated, or if the chip at `/dev/i2c-0` `0x18` is not a
/// recognised accelerometer.
///
/// **Source:** Onboard accelerometer on `/dev/i2c-0` address `0x18` (unused by stock firmware).
/// **Status:** Bus address and orientation read from the firmware device tree; chip identity and
/// real-car calibration not yet confirmed in a car.
pub const FORWARD_G: Signal<f32> = local_signal(SignalKey::ForwardG, 1 << 9);

/// Lateral acceleration in standard gravities (`g`); positive to the left (left turn), negative
/// to the right (right turn). Road slopes count: camber adds a component of gravity along the
/// car's axes.
///
/// Always produced in pairs with [`FORWARD_G`] from the same accelerometer sample, so an app may
/// `zip` their [`crate::Car::arrivals`]. Unknown until the car has stood still for two seconds so
/// the sensor's gravity axis can be calibrated, or if the chip at `/dev/i2c-0` `0x18` is not a
/// recognised accelerometer.
///
/// **Source:** Onboard accelerometer on `/dev/i2c-0` address `0x18` (unused by stock firmware).
/// **Status:** Bus address and orientation read from the firmware device tree; chip identity and
/// real-car calibration not yet confirmed in a car.
pub const SIDEWAYS_G: Signal<f32> = local_signal(SignalKey::SidewaysG, 1 << 10);

/// Bit mask covering the local accelerometer signals ([`FORWARD_G`] and [`SIDEWAYS_G`]).
#[allow(dead_code)]
pub(crate) const ACCEL_MASK: u32 = FORWARD_G.bit | SIDEWAYS_G.bit;

/// Expands a requested bit mask into `SensorFramework` signal IDs only (never accelerometer axes),
/// automatically including companion validity/inhibit gates and speed when accelerometer signals
/// are requested (needed for 2-second standstill calibration).
#[allow(dead_code)]
pub(crate) fn sensor_ids_from_mask(mask: u32) -> Vec<i32> {
    let effective = if mask & ACCEL_MASK != 0 { mask | SPEED_KMH.bit } else { mask };
    let mut ids = Vec::new();
    for entry in SENSOR_TABLE {
        if effective & entry.bit != 0 {
            if !ids.contains(&entry.id) {
                ids.push(entry.id);
            }
            if let Some(gate) = entry.gate
                && !ids.contains(&gate.id)
            {
                ids.push(gate.id);
            }
        }
    }
    ids
}

/// Returns the companion validity/inhibit gate for `key`, if any.
pub(crate) fn validity_gate(key: SignalKey) -> Option<ValidityGate> {
    let SignalKey::Sensor(id) = key else {
        return None;
    };
    SENSOR_TABLE.iter().find(|e| e.id == id).and_then(|e| e.gate)
}

/// Returns `true` when `id` is an active-high inhibit flag whose `1` value `SensorFramework`
/// never invents (so a `1` counts immediately even from a cached `Read`).
pub(crate) const fn is_active_high_inhibit(id: i32) -> bool {
    id == CONSO_INHIBIT_ID || id == RANGE_INHIBIT_ID
}

/// Decodes raw `SensorFramework` bytes for `id` once at the wire boundary.
///
/// Returns `None` for unknown signal IDs, truncated payloads, or invalid CAN sentinels.
pub(crate) fn decode_sensor(id: i32, data: &[u8]) -> Option<SignalValue> {
    let entry = SENSOR_TABLE.iter().find(|e| e.id == id)?;
    (entry.decode)(data)
}

fn decode_u16_be(data: &[u8]) -> Option<u16> {
    let bytes: [u8; 2] = data.get(..2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

fn decode_u8(data: &[u8]) -> Option<SignalValue> {
    data.first().copied().map(SignalValue::U8)
}

fn decode_bit_flag(data: &[u8]) -> Option<SignalValue> {
    match *data.first()? {
        0 => Some(SignalValue::Bool(false)),
        1 => Some(SignalValue::Bool(true)),
        _ => None,
    }
}

fn decode_stop_start(data: &[u8]) -> Option<SignalValue> {
    match *data.first()? {
        0 => Some(SignalValue::StopStart(StopStart::On)),
        1 => Some(SignalValue::StopStart(StopStart::Off)),
        2 => Some(SignalValue::StopStart(StopStart::Fault)),
        _ => None,
    }
}

fn decode_ignition(data: &[u8]) -> Option<SignalValue> {
    // CAN 0x0F6 ETAT_PRINCIP_SEV: 0 = Arret (off), 1 = Contact (on), 2 = DEM (cranking), 3 = invalid.
    match *data.first()? {
        0 => Some(SignalValue::Bool(false)),
        1 | 2 => Some(SignalValue::Bool(true)),
        _ => None,
    }
}

fn decode_speed_kmh(data: &[u8]) -> Option<SignalValue> {
    let raw = decode_u16_be(data)?;
    (raw != 0xffff).then(|| SignalValue::F32(f32::from(raw) * 0.01))
}

fn decode_engine_rpm(data: &[u8]) -> Option<SignalValue> {
    let raw = decode_u16_be(data)?;
    (raw != 0xffff).then(|| SignalValue::F32(f32::from(raw) * 0.125))
}

fn decode_gear(data: &[u8]) -> Option<SignalValue> {
    match *data.first()? {
        0 => Some(SignalValue::Gear(Gear::Park)),
        1 => Some(SignalValue::Gear(Gear::Reverse)),
        2 => Some(SignalValue::Gear(Gear::Neutral)),
        3 => Some(SignalValue::Gear(Gear::Drive(None))),
        n @ 4..=9 => Some(SignalValue::Gear(Gear::Drive(Some(n - 3)))),
        n @ 10..=15 => Some(SignalValue::Gear(Gear::Manual(n - 9))),
        _ => None,
    }
}

fn decode_accelerator_percent(data: &[u8]) -> Option<SignalValue> {
    let raw = *data.first()?;
    (raw <= 200).then(|| SignalValue::F32(f32::from(raw) * 0.5))
}

fn decode_consumption_tenths(data: &[u8]) -> Option<SignalValue> {
    let raw = decode_u16_be(data)?;
    (raw <= 300).then(|| SignalValue::F32(f32::from(raw) * 0.1))
}

fn decode_range_km(data: &[u8]) -> Option<SignalValue> {
    let raw = decode_u16_be(data)?;
    (raw <= 2000).then(|| SignalValue::F32(f32::from(raw)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_decoders_parse_can_bytes_and_reject_sentinels_and_unknown_ids() {
        assert_eq!(decode_sensor(SPEED_KMH_ID, &[0x20, 0x99]), Some(SignalValue::F32(83.45)));
        assert_eq!(decode_sensor(SPEED_KMH_ID, &[0xff, 0xff]), None);
        assert_eq!(decode_sensor(SPEED_KMH_ID, &[0x00]), None);

        assert_eq!(decode_sensor(ENGINE_RPM_ID, &[0x43, 0x30]), Some(SignalValue::F32(2150.0)));
        assert_eq!(decode_sensor(ENGINE_RPM_ID, &[0xff, 0xff]), None);

        assert_eq!(decode_sensor(ACCELERATOR_PERCENT_ID, &[75]), Some(SignalValue::F32(37.5)));
        assert_eq!(decode_sensor(ACCELERATOR_PERCENT_ID, &[201]), None);
        assert_eq!(decode_sensor(ACCELERATOR_PERCENT_ID, &[0xff]), None);

        assert_eq!(decode_sensor(CONSUMPTION_ID, &[0x00, 58]), Some(SignalValue::F32(5.8)));
        assert_eq!(decode_sensor(CONSUMPTION_ID, &[0x01, 0x2d]), None); // 301 > 300
        assert_eq!(decode_sensor(CONSUMPTION_ID, &[0xff, 0xff]), None);

        assert_eq!(decode_sensor(TRIP_CONSUMPTION_ID, &[0x00, 61]), Some(SignalValue::F32(6.1)));
        assert_eq!(decode_sensor(TRIP_CONSUMPTION_ID, &[0xff, 0xff]), None);

        assert_eq!(decode_sensor(RANGE_KM_ID, &[0x02, 0x1c]), Some(SignalValue::F32(540.0)));
        assert_eq!(decode_sensor(RANGE_KM_ID, &[0x07, 0xd1]), None); // 2001 > 2000
        assert_eq!(decode_sensor(RANGE_KM_ID, &[0xff, 0xff]), None);

        assert_eq!(decode_sensor(SPEED_VALID_ID, &[0]), Some(SignalValue::Bool(false)));
        assert_eq!(decode_sensor(SPEED_VALID_ID, &[1]), Some(SignalValue::Bool(true)));
        assert_eq!(decode_sensor(SPEED_VALID_ID, &[2]), None);

        assert_eq!(decode_sensor(9999, &[0x01]), None);
    }

    #[test]
    fn gear_decodes_all_valid_nibbles_and_rejects_out_of_range() {
        let cases = [
            (0, Gear::Park),
            (1, Gear::Reverse),
            (2, Gear::Neutral),
            (3, Gear::Drive(None)),
            (4, Gear::Drive(Some(1))),
            (9, Gear::Drive(Some(6))),
            (10, Gear::Manual(1)),
            (15, Gear::Manual(6)),
        ];
        for (byte, expected) in cases {
            assert_eq!(decode_sensor(GEAR_ID, &[byte]), Some(SignalValue::Gear(expected)));
        }
        assert_eq!(decode_sensor(GEAR_ID, &[16]), None);
        assert_eq!(decode_sensor(GEAR_ID, &[]), None);
    }

    #[test]
    fn value_type_f32_rejects_non_finite_values() {
        assert_eq!(0.35f32.wrap(), Some(SignalValue::F32(0.35)));
        assert_eq!(f32::NAN.wrap(), None);
        assert_eq!(f32::INFINITY.wrap(), None);
        assert_eq!(f32::NEG_INFINITY.wrap(), None);
    }

    #[test]
    fn sensor_ids_from_mask_includes_companion_validity_and_inhibit_gates() {
        assert_eq!(sensor_ids_from_mask(SPEED_KMH.bit), vec![SPEED_KMH_ID, SPEED_VALID_ID]);
        assert_eq!(
            sensor_ids_from_mask(CONSUMPTION_L_PER_100KM.bit | TRIP_CONSUMPTION_L_PER_100KM.bit),
            vec![CONSUMPTION_ID, CONSO_INHIBIT_ID, TRIP_CONSUMPTION_ID]
        );
        assert_eq!(sensor_ids_from_mask(RANGE_KM.bit), vec![RANGE_KM_ID, RANGE_INHIBIT_ID]);
    }
}
