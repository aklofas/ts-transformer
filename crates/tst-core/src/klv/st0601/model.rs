//! ST 0601 typed model — the `UasDatalinkLs` flat struct plus derived
//! read-only views (`GeoPoint`, `Attitude`, `FieldOfView`, `Corners`)
//! and the encode-side `EncodeConfig`.

use crate::error::KlvFieldError;
use crate::klv::pack::OwnedRawField;
use crate::klv::universal_label::UniversalLabel;
use alloc::string::String;
use alloc::vec::Vec;

use super::packs::{
    AirbaseLocations, ControlCommand, CountryCodes, ImageHorizonPixels, MetadataSubstreamId,
    PayloadList, SensorFrameRate, ViewDomain, WavelengthRecord, Waypoint, WeaponsStore,
};

crate::binding_record! {
    /// One ST 0601 UAS Datalink Local Set, one field per tag.
    ///
    /// A field whose doc states a range is checked when the record is
    /// encoded: under the default out-of-range policy a value outside it is an
    /// `OutOfRange` encode error; see [`OutOfRangePolicy`] for the tags that can
    /// carry the spec's Out-of-Range indicator instead.
    ///
    /// The composite views (sensor position, platform and sensor attitude, field
    /// of view, frame center and corners) are accessors that return nothing when
    /// a component they combine is absent or was sent as "no value"; where the
    /// standard has two items for a component they prefer the full-range,
    /// extended or ellipsoid one.
    #[must_use]
    #[derive(Debug, Clone, PartialEq)]
    pub struct UasDatalinkLs {
        /// The 16-byte SMPTE universal label that opens the local set.
        @[custom] pub universal_label: UniversalLabel,
        /// The version byte the label declares.
        pub declared_version: u8,

        // Identity
        pub mission_id: Option<String>,
        pub platform_tail_number: Option<String>,
        pub platform_designation: Option<String>,
        pub image_source_sensor: Option<String>,
        pub image_coordinate_system: Option<String>,
        pub platform_call_sign: Option<String>,
        pub uas_ls_version: Option<u8>,

        // Time
        pub timestamp_us: Option<u64>,

        // Platform state
        /// Item 5: Platform Heading Angle — encode range [0, 360] deg (uint16).
        pub platform_heading_deg: Option<f64>,
        /// Item 6: Platform Pitch Angle — encode range [-20, 20] deg (int16).
        /// For the full ±90° range use [`Self::platform_pitch_full_deg`] (Item 90).
        pub platform_pitch_deg: Option<f64>,
        /// Item 7: Platform Roll Angle — encode range [-50, 50] deg (int16).
        /// For the full ±90° range use [`Self::platform_roll_full_deg`] (Item 91).
        pub platform_roll_deg: Option<f64>,
        /// Item 8: Platform True Airspeed — encode range [0, 255] m/s (uint8).
        pub platform_true_airspeed: Option<f64>,
        /// Item 9: Platform Indicated Airspeed — encode range [0, 255] m/s (uint8).
        pub platform_indicated_airspeed: Option<f64>,
        /// Item 90: Platform Pitch Angle (Full) — encode range [-90, 90] deg (int32).
        /// Full-range twin of [`Self::platform_pitch_deg`] (Item 6, ±20°).
        pub platform_pitch_full_deg: Option<f64>,
        /// Item 91: Platform Roll Angle (Full) — encode range [-90, 90] deg (int32).
        /// Full-range twin of [`Self::platform_roll_deg`] (Item 7, ±50°).
        pub platform_roll_full_deg: Option<f64>,
        /// Item 94: MIIS Core Identifier (MISB ST 1204 binary format).
        /// Raw bytes — decode/inspect via [`crate::klv::st1204`]. At most
        /// 50 bytes (ST 0601.19 §8.94 Max Length, which the standard calls a
        /// recommended maximum and this library enforces): a longer value is
        /// refused on encode as longer than its item allows, and is a field
        /// error on decode.
        @[custom] pub miis_core_id: Option<Vec<u8>>,
        /// Item 50: Platform Angle of Attack — encode range [-20, 20] deg (int16).
        pub platform_angle_of_attack_deg: Option<f64>,

        // Sensor pose & position
        /// Item 13: Sensor Latitude — encode range [-90, 90] deg (int32).
        pub sensor_lat_deg: Option<f64>,
        /// Item 14: Sensor Longitude — encode range [-180, 180] deg (int32).
        pub sensor_lon_deg: Option<f64>,
        /// Item 15: Sensor True Altitude — encode range [-900, 19000] m (uint16).
        pub sensor_alt_m: Option<f64>,
        /// Item 75: Sensor Ellipsoid Height (WGS84) — encode range [-900, 19000] m (uint16).
        /// For the extended [-900, 40000] m range use
        /// [`Self::sensor_ellipsoid_height_extended_m`] (Item 104, IMAPB).
        /// Per ST 0601.19 requirements 0601.9-20/-21, a decoder that
        /// understands Item 104 shall use it and ignore this restricted
        /// twin when both are present; this struct populates both fields
        /// on decode — prefer [`Self::sensor_ellipsoid_height_extended_m`]
        /// when producing new records.
        pub sensor_ellipsoid_height_m: Option<f64>,
        /// Item 16: Sensor Horizontal FOV — encode range [0, 180] deg (uint16).
        pub sensor_hfov_deg: Option<f64>,
        /// Item 17: Sensor Vertical FOV — encode range [0, 180] deg (uint16).
        pub sensor_vfov_deg: Option<f64>,
        /// Item 18: Sensor Relative Azimuth — encode range [0, 360] deg (uint32).
        pub sensor_rel_az_deg: Option<f64>,
        /// Item 19: Sensor Relative Elevation — encode range [-180, 180] deg (int32).
        pub sensor_rel_el_deg: Option<f64>,
        /// Item 20: Sensor Relative Roll — encode range [0, 360] deg (uint32).
        pub sensor_rel_roll_deg: Option<f64>,

        // Ranging & frame center
        /// Item 21: Slant Range — encode range [0, 5000000] m (uint32).
        pub slant_range_m: Option<f64>,
        /// Item 22: Target Width — encode range [0, 10000] m (uint16).
        /// For the extended [0, 1500000] m range use
        /// [`Self::target_width_extended_m`] (Item 96, IMAPB).
        /// Per ST 0601.19 requirements 0601.9-20/-21, a decoder that
        /// understands Item 96 shall use it and ignore this restricted
        /// twin when both are present; this struct populates both fields
        /// on decode — prefer [`Self::target_width_extended_m`] when
        /// producing new records.
        pub target_width_m: Option<f64>,
        /// Item 23: Frame Center Latitude — encode range [-90, 90] deg (int32).
        pub frame_center_lat_deg: Option<f64>,
        /// Item 24: Frame Center Longitude — encode range [-180, 180] deg (int32).
        pub frame_center_lon_deg: Option<f64>,
        /// Item 25: Frame Center Elevation — encode range [-900, 19000] m (uint16).
        pub frame_center_elev_m: Option<f64>,
        /// Item 78: Frame Center Height Above Ellipsoid (WGS84) — encode range
        /// [-900, 19000] m (uint16).
        pub frame_center_ellipsoid_height_m: Option<f64>,

        // Image corners — offsets from frame center (tags 26-33)
        /// Item 26: Offset Corner Latitude Point 1 — encode range [-0.075, 0.075] deg (int16).
        /// For the full latitude range use [`Self::corner_lat_p1_deg`] (Item 82, ±90°).
        pub corner_lat_offset_p1_deg: Option<f64>,
        /// Item 27: Offset Corner Longitude Point 1 — encode range [-0.075, 0.075] deg (int16).
        /// For the full longitude range use [`Self::corner_lon_p1_deg`] (Item 83, ±180°).
        pub corner_lon_offset_p1_deg: Option<f64>,
        /// Item 28: Offset Corner Latitude Point 2 — encode range [-0.075, 0.075] deg (int16).
        /// For the full latitude range use [`Self::corner_lat_p2_deg`] (Item 84, ±90°).
        pub corner_lat_offset_p2_deg: Option<f64>,
        /// Item 29: Offset Corner Longitude Point 2 — encode range [-0.075, 0.075] deg (int16).
        /// For the full longitude range use [`Self::corner_lon_p2_deg`] (Item 85, ±180°).
        pub corner_lon_offset_p2_deg: Option<f64>,
        /// Item 30: Offset Corner Latitude Point 3 — encode range [-0.075, 0.075] deg (int16).
        /// For the full latitude range use [`Self::corner_lat_p3_deg`] (Item 86, ±90°).
        pub corner_lat_offset_p3_deg: Option<f64>,
        /// Item 31: Offset Corner Longitude Point 3 — encode range [-0.075, 0.075] deg (int16).
        /// For the full longitude range use [`Self::corner_lon_p3_deg`] (Item 87, ±180°).
        pub corner_lon_offset_p3_deg: Option<f64>,
        /// Item 32: Offset Corner Latitude Point 4 — encode range [-0.075, 0.075] deg (int16).
        /// For the full latitude range use [`Self::corner_lat_p4_deg`] (Item 88, ±90°).
        pub corner_lat_offset_p4_deg: Option<f64>,
        /// Item 33: Offset Corner Longitude Point 4 — encode range [-0.075, 0.075] deg (int16).
        /// For the full longitude range use [`Self::corner_lon_p4_deg`] (Item 89, ±180°).
        pub corner_lon_offset_p4_deg: Option<f64>,

        // Image corners — full lat/lon (tags 82-89, ST 0601.13+)
        /// Item 82: Corner Latitude Point 1 (Full) — encode range [-90, 90] deg (int32).
        /// Full-range twin of [`Self::corner_lat_offset_p1_deg`] (Item 26, ±0.075°).
        pub corner_lat_p1_deg: Option<f64>,
        /// Item 83: Corner Longitude Point 1 (Full) — encode range [-180, 180] deg (int32).
        /// Full-range twin of [`Self::corner_lon_offset_p1_deg`] (Item 27, ±0.075°).
        pub corner_lon_p1_deg: Option<f64>,
        /// Item 84: Corner Latitude Point 2 (Full) — encode range [-90, 90] deg (int32).
        /// Full-range twin of [`Self::corner_lat_offset_p2_deg`] (Item 28, ±0.075°).
        pub corner_lat_p2_deg: Option<f64>,
        /// Item 85: Corner Longitude Point 2 (Full) — encode range [-180, 180] deg (int32).
        /// Full-range twin of [`Self::corner_lon_offset_p2_deg`] (Item 29, ±0.075°).
        pub corner_lon_p2_deg: Option<f64>,
        /// Item 86: Corner Latitude Point 3 (Full) — encode range [-90, 90] deg (int32).
        /// Full-range twin of [`Self::corner_lat_offset_p3_deg`] (Item 30, ±0.075°).
        pub corner_lat_p3_deg: Option<f64>,
        /// Item 87: Corner Longitude Point 3 (Full) — encode range [-180, 180] deg (int32).
        /// Full-range twin of [`Self::corner_lon_offset_p3_deg`] (Item 31, ±0.075°).
        pub corner_lon_p3_deg: Option<f64>,
        /// Item 88: Corner Latitude Point 4 (Full) — encode range [-90, 90] deg (int32).
        /// Full-range twin of [`Self::corner_lat_offset_p4_deg`] (Item 32, ±0.075°).
        pub corner_lat_p4_deg: Option<f64>,
        /// Item 89: Corner Longitude Point 4 (Full) — encode range [-180, 180] deg (int32).
        /// Full-range twin of [`Self::corner_lon_offset_p4_deg`] (Item 33, ±0.075°).
        pub corner_lon_p4_deg: Option<f64>,

        // Target location & tracking (tags 40-46)
        /// Item 40: Target Location Latitude — encode range [-90, 90] deg (int32).
        pub target_location_lat_deg: Option<f64>,
        /// Item 41: Target Location Longitude — encode range [-180, 180] deg (int32).
        pub target_location_lon_deg: Option<f64>,
        /// Item 42: Target Location Elevation — encode range [-900, 19000] m (uint16).
        pub target_location_elev_m: Option<f64>,
        /// Item 43: Target Track Gate Width — encode range [0, 510] px (uint8).
        pub target_track_gate_width_px: Option<f64>,
        /// Item 44: Target Track Gate Height — encode range [0, 510] px (uint8).
        pub target_track_gate_height_px: Option<f64>,
        /// Item 45: Target Error Estimate - CE90 — encode range [0, 4095] m (uint16).
        pub target_error_ce90_m: Option<f64>,
        /// Item 46: Target Error Estimate - LE90 — encode range [0, 4095] m (uint16).
        pub target_error_le90_m: Option<f64>,

        // Weather / atmospheric (tags 35-38, 49, 53-55)
        /// Item 35: Wind Direction — encode range [0, 360] deg (uint16).
        pub wind_direction_deg: Option<f64>,
        /// Item 36: Wind Speed — encode range [0, 100] m/s (uint8).
        pub wind_speed: Option<f64>,
        /// Item 37: Static Pressure — encode range [0, 5000] mbar (uint16).
        pub static_pressure_mbar: Option<f64>,
        /// Item 38: Density Altitude — encode range [-900, 19000] m (uint16).
        /// For the extended [-900, 40000] m range use
        /// [`Self::density_altitude_extended_m`] (Item 103, IMAPB).
        /// Per ST 0601.19 requirements 0601.9-20/-21, a decoder that
        /// understands Item 103 shall use it and ignore this restricted
        /// twin when both are present; this struct populates both fields
        /// on decode — prefer [`Self::density_altitude_extended_m`] when
        /// producing new records.
        pub density_altitude_m: Option<f64>,
        /// Item 49: Differential Pressure — encode range [0, 5000] mbar (uint16).
        pub differential_pressure_mbar: Option<f64>,
        /// Item 53: Airfield Barometric Pressure — encode range [0, 5000] mbar (uint16).
        pub airfield_barometric_pressure_mbar: Option<f64>,
        /// Item 54: Airfield Elevation — encode range [-900, 19000] m (uint16).
        pub airfield_elevation_m: Option<f64>,
        /// Item 55: Relative Humidity — encode range [0, 100] % (uint8).
        pub relative_humidity_pct: Option<f64>,

        // Extended platform state (tags 51, 52, 56-58, 64, 92, 93)
        /// Item 51: Platform Vertical Speed — encode range [-180, 180] m/s (int16).
        pub platform_vertical_speed: Option<f64>,
        /// Item 52: Platform Sideslip Angle — encode range [-20, 20] deg (int16).
        /// For the full ±180° range use [`Self::platform_sideslip_full_deg`] (Item 93).
        pub platform_sideslip_deg: Option<f64>,
        /// Item 56: Platform Ground Speed — encode range [0, 255] m/s (uint8).
        pub platform_ground_speed: Option<f64>,
        /// Item 57: Ground Range — encode range [0, 5000000] m (uint32).
        pub ground_range_m: Option<f64>,
        /// Item 58: Platform Fuel Remaining — encode range [0, 10000] kg (uint16).
        pub platform_fuel_remaining_kg: Option<f64>,
        /// Item 64: Platform Magnetic Heading — encode range [0, 360] deg (uint16).
        pub platform_magnetic_heading_deg: Option<f64>,
        /// Item 92: Platform Angle of Attack (Full) — encode range [-90, 90] deg (int32).
        pub platform_angle_of_attack_full_deg: Option<f64>,
        /// Item 93: Platform Sideslip Angle (Full) — encode range [-180, 180] deg (int32).
        /// Full-range twin of [`Self::platform_sideslip_deg`] (Item 52, ±20°).
        pub platform_sideslip_full_deg: Option<f64>,

        // Alternate platform (tags 67-69, 71, 76)
        /// Item 67: Alternate Platform Latitude — encode range [-90, 90] deg (int32).
        pub alternate_platform_lat_deg: Option<f64>,
        /// Item 68: Alternate Platform Longitude — encode range [-180, 180] deg (int32).
        pub alternate_platform_lon_deg: Option<f64>,
        /// Item 69: Alternate Platform Altitude — encode range [-900, 19000] m (uint16).
        /// Not to be confused with [`Self::alternate_platform_ellipsoid_height_extended_m`]
        /// (Item 105) — Item 105 extends Item 76 (Alternate Platform Ellipsoid
        /// Height, a WGS84 ellipsoid-height item), not this plain-altitude item;
        /// Item 69 has no IMAPB extended-range twin of its own. Per ST 0601.19
        /// §8.105, legacy systems preferring one representation should favor
        /// Item 105 over Item 76 over this item — consistent with the
        /// requirements 0601.9-20/-21 extended-representation precedence rule
        /// on the 76/105 pair (see [`Self::alternate_platform_ellipsoid_height_m`]).
        pub alternate_platform_alt_m: Option<f64>,
        /// Item 71: Alternate Platform Heading — encode range [0, 360] deg (uint16).
        pub alternate_platform_heading_deg: Option<f64>,
        /// Item 76: Alternate Platform Ellipsoid Height (WGS84) — encode range
        /// [-900, 19000] m (uint16). For the extended
        /// [-900, 40000] m range use
        /// [`Self::alternate_platform_ellipsoid_height_extended_m`] (Item 105, IMAPB).
        /// Per ST 0601.19 requirements 0601.9-20/-21, a decoder that
        /// understands Item 105 shall use it and ignore this restricted
        /// twin when both are present; this struct populates both fields
        /// on decode — prefer
        /// [`Self::alternate_platform_ellipsoid_height_extended_m`] when
        /// producing new records.
        pub alternate_platform_ellipsoid_height_m: Option<f64>,

        // Sensor velocity (tags 79-80)
        /// Item 79: Sensor North Velocity — encode range [-327, 327] m/s (int16).
        pub sensor_north_velocity: Option<f64>,
        /// Item 80: Sensor East Velocity — encode range [-327, 327] m/s (int16).
        pub sensor_east_velocity: Option<f64>,

        // Extended-range items (ST 1201.5 IMAPB-encoded, tags 96-134).
        // Unlike the fixed-width LinearRange fields above, IMAPB
        // wire values decode at any length 1..=max_len and encode at
        // default_len; out-of-range encodes error by default or, under
        // `OutOfRangePolicy::Indicator`, emit the tag's ST 1201.5
        // BelowMin/AboveMax special (see `Self::imapb_specials`).
        /// Item 96: Target Width Extended — ST 1201.5 IMAPB range
        /// [0, 1500000] m, wire length 1..=8 bytes (encode emits 3 bytes).
        /// Extended-range twin of [`Self::target_width_m`] (Item 22, uint16,
        /// [0, 10000] m) — see that field's docs for the ST 0601.19
        /// extended-representation precedence rule (prefer this field).
        ///
        /// This and the thirteen fields after it (Items 96 to 134) are the
        /// IMAPB items. A decode gives such a field its range's minimum or
        /// maximum when the item was sent as the overflow signal
        /// `BelowMin` or `AboveMax`, and lists the signal in
        /// [`Self::imapb_specials`]: beside its entry there a range end is
        /// a signal, not a measurement, and is written back as the signal.
        pub target_width_extended_m: Option<f64>,
        /// Item 103: Density Altitude Extended — ST 1201.5 IMAPB range
        /// [-900, 40000] m, wire length 1..=8 bytes (encode emits 3 bytes).
        /// Extended-range twin of [`Self::density_altitude_m`] (Item 38,
        /// uint16, [-900, 19000] m) — see that field's docs for the
        /// ST 0601.19 extended-representation precedence rule (prefer this
        /// field).
        pub density_altitude_extended_m: Option<f64>,
        /// Item 104: Sensor Ellipsoid Height Extended — ST 1201.5 IMAPB range
        /// [-900, 40000] m, wire length 1..=8 bytes (encode emits 3 bytes).
        /// Extended-range twin of [`Self::sensor_ellipsoid_height_m`]
        /// (Item 75, uint16, [-900, 19000] m) — see that field's docs for
        /// the ST 0601.19 extended-representation precedence rule (prefer
        /// this field). When the item was sent as an overflow signal the
        /// field holds a range end (see [`Self::imapb_specials`]) while
        /// [`Self::sensor_position`] and the CoT converters take the item
        /// as sent with no value: the view has no value although this field
        /// holds a number.
        pub sensor_ellipsoid_height_extended_m: Option<f64>,
        /// Item 105: Alternate Platform Ellipsoid Height Extended —
        /// ST 1201.5 IMAPB range [-900, 40000] m, wire length 1..=8 bytes
        /// (encode emits 3 bytes). Extended-range twin
        /// of [`Self::alternate_platform_ellipsoid_height_m`] (Item 76,
        /// uint16, [-900, 19000] m) — see that field's docs for the
        /// ST 0601.19 extended-representation precedence rule (prefer this
        /// field); see also [`Self::alternate_platform_alt_m`]
        /// (Item 69) for the disambiguation from plain (non-ellipsoid) altitude.
        pub alternate_platform_ellipsoid_height_extended_m: Option<f64>,
        /// Item 109: Range To Recovery Location — distance from current
        /// position to airframe recovery position. ST 1201.5 IMAPB range
        /// [0, 21000] km, wire length 1..=4 bytes (encode emits 3 bytes).
        pub range_to_recovery_km: Option<f64>,
        /// Item 112: Platform Course Angle — direction the aircraft is
        /// moving relative to True North. ST 1201.5 IMAPB range [0, 360] deg,
        /// wire length 1..=8 bytes (encode emits 2 bytes).
        pub platform_course_angle_deg: Option<f64>,
        /// Item 113: Altitude AGL — Above Ground Level height above the
        /// ground/water. ST 1201.5 IMAPB range [-900, 40000] m, wire length
        /// 1..=4 bytes (encode emits 3 bytes).
        pub altitude_agl_m: Option<f64>,
        /// Item 114: Radar Altimeter — height above the ground/water as
        /// reported by a RADAR altimeter (AGL, see [`Self::altitude_agl_m`]).
        /// ST 1201.5 IMAPB range [-900, 40000] m, wire length 1..=4 bytes
        /// (encode emits 3 bytes).
        pub radar_altimeter_m: Option<f64>,
        /// Item 117: Sensor Azimuth Rate — rate the sensor's azimuth angle
        /// is changing. ST 1201.5 IMAPB range [-1000, 1000] deg/s, wire
        /// length 1..=4 bytes (encode emits 2 bytes).
        pub sensor_azimuth_rate_dps: Option<f64>,
        /// Item 118: Sensor Elevation Rate — rate the sensor's elevation
        /// angle is changing. ST 1201.5 IMAPB range [-1000, 1000] deg/s,
        /// wire length 1..=4 bytes (encode emits 3 bytes).
        pub sensor_elevation_rate_dps: Option<f64>,
        /// Item 119: Sensor Roll Rate — rate the sensor's roll angle is
        /// changing. ST 1201.5 IMAPB range [-1000, 1000] deg/s, wire length
        /// 1..=4 bytes (encode emits 2 bytes).
        pub sensor_roll_rate_dps: Option<f64>,
        /// Item 120: On-board MI Storage Percent Full — amount of on-board
        /// Motion Imagery storage used, as a percentage of total storage.
        /// ST 1201.5 IMAPB range [0, 100] %, wire length 1..=3 bytes (encode
        /// emits 2 bytes).
        pub mi_storage_percent_full: Option<f64>,
        /// Item 132: Transmission Frequency — radio frequency used to
        /// transmit the Motion Imagery. ST 1201.5 IMAPB range [1, 99999] MHz,
        /// wire length 1..=4 bytes (encode emits 3 bytes). First IMAPB
        /// item whose own tag number is 2-byte BER-OID encoded (like Items
        /// 129/135 in the raw/UTF-8 set).
        pub transmission_frequency_mhz: Option<f64>,
        /// Item 134: Zoom Percentage — for a variable-zoom system, the
        /// percentage of zoom. ST 1201.5 IMAPB range [0, 100] %, wire length
        /// 1..=4 bytes (encode emits 2 bytes).
        pub zoom_percentage: Option<f64>,

        // Var-length int/enum items (ST 0601, tags 110-139) —
        // MISB variable-length truncatable integer encoding (see
        // `crate::klv::length::{read_var_uint, read_var_int}`): the TLV
        // length IS the byte count (not BER-OID), decode accepts any wire
        // length 1..=max_len, encode always emits the shortest form. Direct
        // integers/enums, not IMAPB-scaled floats.
        /// Item 110: Time Airborne — cumulative time the platform has been
        /// airborne. MISB var-length uint, wire length 1..=4 bytes (seconds).
        pub time_airborne_s: Option<u32>,
        /// Item 111: Propulsion Unit Speed — rotational speed of the
        /// platform's propulsion unit. MISB var-length uint, wire length
        /// 1..=4 bytes (RPM).
        pub propulsion_unit_speed_rpm: Option<u32>,
        /// Item 123: Number of NAVSATs in View — count of navigation
        /// satellites contributing to the platform's position solution.
        /// MISB var-length uint, wire length 1 byte.
        pub navsats_in_view: Option<u8>,
        /// Item 124: Positioning Method Source — bitfield naming which
        /// satellite positioning system(s) contributed to the platform's
        /// position solution. MISB var-length uint, wire length 1 byte.
        ///
        /// | Bit | System |
        /// |---:|---|
        /// | 0 | INS |
        /// | 1 | GPS |
        /// | 2 | Galileo |
        /// | 3 | QZSS |
        /// | 4 | NAVIC |
        /// | 5 | GLONASS |
        /// | 6 | BeiDou-1 |
        /// | 7 | BeiDou-2 |
        ///
        /// Per ST 0601.19 §8.124 a conformant producer sets at least one bit
        /// (an all-zero value is out of the item's declared `1..255` range);
        /// decode stays lenient and does not reject `0x00`.
        pub positioning_method_source: Option<u8>,
        /// Item 125: Platform Status — operational status of the platform.
        /// MISB var-length uint, wire length 1 byte. See [`PlatformStatus`].
        @[custom] @[java("platformStatusCode")] pub platform_status: Option<PlatformStatus>,
        /// Item 126: Sensor Control Mode — what is currently controlling
        /// the sensor. MISB var-length uint, wire length 1 byte. See
        /// [`SensorControlMode`].
        @[custom] @[java("sensorControlModeCode")] pub sensor_control_mode: Option<SensorControlMode>,
        /// Item 131: Take-off Time — MISB ST 0603 timestamp of the
        /// platform's take-off. MISB var-length uint, wire length 1..=8
        /// bytes (microseconds).
        pub take_off_time_us: Option<u64>,
        /// Item 133: On-board MI Storage Capacity — total on-board Motion
        /// Imagery storage capacity (compare
        /// [`Self::mi_storage_percent_full`], Item 120, the used
        /// percentage of that capacity). MISB var-length uint, wire length
        /// 1..=4 bytes (gigabytes).
        pub mi_storage_capacity_gb: Option<u32>,
        /// Item 136: Leap Seconds — the TAI-UTC leap-second offset in
        /// effect for [`Self::timestamp_us`]. MISB var-length int, wire
        /// length 1..=4 bytes (seconds).
        pub leap_seconds: Option<i32>,
        /// Item 137: Correction Offset — signed correction applied to a
        /// platform time source (e.g. GPS-disciplined clock drift). MISB
        /// var-length int, wire length 1..=8 bytes (microseconds).
        ///
        /// **Spec typo:** ST 0601.19 §8.137 prints this item's decode type as
        /// "KLVuint" (unsigned), but its own worked example only decodes
        /// correctly as SIGNED (MISB var-length int) — this implementation
        /// follows the worked example, not the printed type name.
        pub correction_offset_us: Option<i64>,
        /// Item 139: Active Payloads — bitmask of which Payload IDs (Item
        /// 138, Payload List — [`Self::payload_list`]) are currently active.
        /// Raw bytes, LSB-first within each byte: bit `i` of byte 0 is
        /// Payload ID `i` (0-7), byte 1 covers IDs 8-15, and so on
        /// (multi-byte extends upward).
        pub active_payloads: Option<Vec<u8>>,

        // Misc
        /// Item 47: Generic Flag Data — bitfield per ST 0601.19 Table 3:
        /// bit 0 laser range on, bit 1 auto-track on, bit 2 IR polarity
        /// (set = black hot), bit 3 icing detected, bit 4 slant range
        /// measured (vs. calculated), bit 5 image invalid, bits 6-7 reserved.
        pub generic_flag_data: Option<u8>,
        /// Tag 48: the ST 0102 Security Local Set body bytes (no universal-label
        /// prefix). Pass-through bytes; consumers needing typed access decode
        /// them with the ST 0102 decoder.
        pub security_local_set: Option<Vec<u8>>,
        /// Item 73: MISB ST 0806 Remote Video Terminal LS bytes.
        /// Pass-through bytes; consumers needing typed access decode them with
        /// the ST 0806 decoder (see [`crate::klv::st0806`] for the typed layer).
        pub rvt: Option<Vec<u8>>,
        /// Tag 74 — VMTI Local Set (MISB ST 0903). Pass-through bytes;
        /// consumers needing typed access decode them with the ST 0903
        /// decoder (see [`crate::klv::st0903`] for the typed layer).
        /// Sibling-layer pattern matches `security_local_set` (Tag 48, ST 0102).
        pub vmti: Option<Vec<u8>>,
        /// Item 95: MISB ST 1206 SAR Motion Imagery Local Set bytes.
        /// Pass-through bytes; interior typing deferred.
        pub sar_mi_local_set: Option<Vec<u8>>,
        /// Item 97: MISB ST 1002 Range Image Local Set bytes. Pass-through
        /// bytes; interior typing deferred.
        pub range_image_local_set: Option<Vec<u8>>,
        /// Item 98: MISB ST 1601 Geo-Registration Local Set bytes.
        /// Pass-through bytes; interior typing deferred.
        pub geo_registration_local_set: Option<Vec<u8>>,
        /// Item 99: MISB ST 1602 Composite Imaging Local Set bytes.
        /// Pass-through bytes; interior typing deferred.
        pub composite_imaging_local_set: Option<Vec<u8>>,
        /// Item 100: MISB ST 1607 Segment Local Set bytes, one entry per
        /// occurrence in wire order: the item is multi-use (ST 0601.19
        /// "Multiples Allowed"). Pass-through bytes; interior typing
        /// deferred. The encoders write the entries in the list's order, also
        /// when an Item 102 pack names one (see [`SdccFlpField`]), so a
        /// decode of their output gives the same list. An empty entry is not
        /// a set: the encoder leaves it out (a multi-use item is never
        /// zero-length) and the strict encoder refuses it.
        @[custom] pub segment_local_sets: Vec<Vec<u8>>,
        /// Item 101: MISB ST 1607 Amend Local Set bytes, one entry per
        /// occurrence in wire order: the item is multi-use (ST 0601.19
        /// "Multiples Allowed"). Pass-through bytes; interior typing
        /// deferred. The encoders write the entries in the list's order, also
        /// when an Item 102 pack names one (see [`SdccFlpField`]), so a
        /// decode of their output gives the same list. An empty entry is not
        /// a set: the encoder leaves it out (a multi-use item is never
        /// zero-length) and the strict encoder refuses it.
        @[custom] pub amend_local_sets: Vec<Vec<u8>>,

        // Raw scalar & string items (tags 39, 60-62, 70, 72, 106-108, 129, 135)
        pub outside_air_temp_c: Option<i8>,
        /// Item 60: Weapon Load — bit-packed nibbles (high→low): store
        /// station, store substation, weapon type, weapon variant. Kept as a
        /// raw opaque 16-bit integer, not a sub-struct — callers needing individual
        /// nibbles shift and mask this value themselves.
        pub weapon_load: Option<u16>,
        pub weapon_fired: Option<u8>,
        pub laser_prf_code: Option<u16>,
        pub alternate_platform_name: Option<String>,
        pub event_start_time_us: Option<u64>,
        pub stream_designator: Option<String>,
        pub operational_base: Option<String>,
        pub broadcast_source: Option<String>,
        pub target_id: Option<String>,
        pub communications_method: Option<String>,

        // Coded enums (tags 34, 63, 77)
        /// Item 34: Icing Detected — icing-detector state. See [`IcingDetected`].
        @[custom] @[java("icingDetectedCode")] pub icing_detected: Option<IcingDetected>,
        /// Item 63: Sensor Field of View Name — named FOV preset. See [`SensorFovName`].
        @[custom] @[java("sensorFovNameCode")] pub sensor_fov_name: Option<SensorFovName>,
        /// Item 77: Operational Mode — operating mode of the portrayed event.
        /// See [`OperationalMode`].
        @[custom] @[java("operationalModeCode")] pub operational_mode: Option<OperationalMode>,

        // Pack & list items
        /// Item 81: Image Horizon Pixels. See [`ImageHorizonPixels`].
        pub image_horizon: Option<ImageHorizonPixels>,
        /// Item 115: Control Command — MULTI-INSTANCE (ST 0601.19 Table 1
        /// "Multiples Allowed" = Yes); every wire occurrence appends one
        /// [`ControlCommand`]. Empty means none were present.
        pub control_commands: Vec<ControlCommand>,
        /// Item 116: Control Command Verification List — BER-OID command ids
        /// the platform has acknowledged/verified.
        pub control_command_verification: Option<Vec<u64>>,
        /// Item 121: Active Wavelength List — BER-OID wavelength ids
        /// currently active (`0` = none active, exclusive per ST 0601.19
        /// §8.121).
        pub active_wavelengths: Option<Vec<u64>>,
        /// Item 127: Sensor Frame Rate Pack. See [`SensorFrameRate`].
        pub sensor_frame_rate: Option<SensorFrameRate>,
        /// Item 143: Metadata Substream Id. See [`MetadataSubstreamId`].
        pub metadata_substream_id: Option<MetadataSubstreamId>,
        /// Item 122: Country Codes. See [`CountryCodes`].
        pub country_codes: Option<CountryCodes>,
        /// Item 128: Wavelengths List. See [`WavelengthRecord`].
        pub wavelengths_list: Option<Vec<WavelengthRecord>>,
        /// Item 130: Airbase Locations. See [`AirbaseLocations`].
        pub airbase_locations: Option<AirbaseLocations>,
        /// Item 138: Payload List. See [`PayloadList`].
        pub payload_list: Option<PayloadList>,
        /// Item 140: Weapons Stores. See [`WeaponsStore`].
        pub weapons_stores: Option<Vec<WeaponsStore>>,
        /// Item 141: Waypoint List. See [`Waypoint`].
        pub waypoint_list: Option<Vec<Waypoint>>,
        /// Item 142: View Domain. See [`ViewDomain`].
        pub view_domain: Option<ViewDomain>,
        /// Item 102: SDCC-FLP (Standard Deviation and Correlation
        /// Coefficient, Floating-Point). MULTI-INSTANCE per ST 0601.19
        /// Table 1 ("Multiples Allowed" = Yes) — the "Refined Source List"
        /// binding: every wire occurrence appends one [`SdccFlpField`],
        /// capturing which preceding items it refines (a zero-length Item
        /// 102 is "unknown" and appends none). See [`SdccFlpField`] for the
        /// capture rule, for where the encoder writes each occurrence, and
        /// for what it does with one it cannot place.
        pub sdcc_flps: Vec<SdccFlpField>,

        // Pass-through
        /// Every tag the typed set does not model, preserved as raw bytes per the
        /// ST 0107.5 §6 future-proof skip rule. An entry whose tag a typed field
        /// owns, or Tag 1, 2 or 65, is refused on encode
        /// (`ReservedTagInUnknown`). An item whose tag is wider than 32 bits is
        /// stepped over by the lenient and the strict decoder and not kept here;
        /// the strict compliance decoder refuses the set, and a patch copies such
        /// an item as it is.
        @[custom] pub unknown: Vec<OwnedRawField>,
        /// Per-field decode failures. Every decode collects them, the strict
        /// ones too: the strict decoder and the strict compliance decoder return `Ok`
        /// with this list filled for a value that breaks none of the rules
        /// they check (an item of the wrong length, for example). A parser
        /// diagnostic: it is not re-encoded. A zero-length optional item is "unknown" (ST 0107.5
        /// §6.3.4): the field stays unset, the tag is listed in
        /// [`Self::zero_length_tags`] and no error is recorded (a
        /// zero-length Item 100, 101, 102 or 115 adds nothing). When a
        /// single-use tag repeats, the last occurrence wins and earlier ones
        /// leave no trace in the typed field, `sentinel_tags`,
        /// `imapb_specials` or `zero_length_tags`.
        @[custom] pub field_errors: Vec<KlvFieldError>,

        /// Tags whose wire value was the INT_MIN sentinel for their signed linear
        /// mapping. INT_MIN is a spec-defined signal (not an error), so the
        /// corresponding typed field is left unset and the tag is recorded
        /// here instead of in `field_errors`.
        ///
        /// Use [`crate::klv::st0601::st0601_sentinel_meaning`] to look up the
        /// spec-defined meaning for each tag (Out of Range / Reserved / N/A).
        ///
        /// **Encode semantics:** an entry is written only while the item's typed
        /// field is unset (a populated field always wins), and only for a
        /// signed linear row (its INT_MIN sentinel, at the row's width); an
        /// entry for any other row writes nothing. A tag listed more than once
        /// is written once, at its last entry. The encoder writes the
        /// single-use typed fields in ascending tag order (an IMAPB overflow
        /// signal among them, at its item's place: see
        /// [`Self::imapb_specials`], and each zero-length item: see
        /// [`Self::zero_length_tags`]), then the Item 102 packs that could not
        /// be placed (a placed one follows the items it refines, which it
        /// takes with it: see [`SdccFlpField`]) and the Item 115 commands,
        /// then the replayed sentinels in list order, then the other
        /// replayed IMAP specials, then `unknown` fields in caller order; it
        /// adds Tag 65 (version) when the record has none, and the trailing
        /// checksum. The sentinel round-trips; the bytes need not match the
        /// input's.
        ///
        /// The composite views and the CoT converters take an item the
        /// encoder would write as its sentinel as sent with no value: a view
        /// that prefers such an item has no value.
        @[custom] pub sentinel_tags: Vec<u32>,

        /// Tags whose ST 1201.5 IMAPB wire value decoded to a spec-defined
        /// special value (§7.2.3 — `+∞`/`−∞`, NaN families, the
        /// MISB-defined `BelowMin`/`AboveMax` overflow signals, or a
        /// user-defined signal) rather than a normal-range float. The
        /// tag+special pair is recorded here and the typed field is left
        /// absent, except for the two overflow signals (below). Use
        /// [`crate::klv::ImapbSpecial`] to inspect which special was
        /// signaled.
        ///
        /// **Encode semantics:** one item per tag is written, for the tag's
        /// LAST entry, and only for an IMAPB row (an entry for any other row
        /// writes nothing), at the shortest length from the item's default to
        /// its maximum that holds the special's payload (a special no length
        /// of the item holds fails with `OutOfRange` naming the item). A
        /// special other than the two overflow signals is written only while
        /// the item's typed field is unset (a populated field wins and the
        /// entry writes nothing), after the typed fields.
        ///
        /// **The two overflow signals** are read and written differently.
        /// A decode of `BelowMin` or `AboveMax` (ST 1201.5 §7.2.3.1; ST
        /// 0601.19 says nothing more of them) gives the typed field the item's
        /// range minimum or maximum and keeps the entry here. So a field that
        /// holds its range end while the tag's last entry is the matching
        /// signal (the minimum with `BelowMin`, the maximum with `AboveMax`)
        /// is a signal, not a measurement: an encode writes the SIGNAL, at the
        /// item's place among the typed fields, and the composite views and
        /// the CoT converters take the item as sent with no value (a view can
        /// have no value while the field holds a number). The signal is written
        /// at the same place when the field is unset. Once the field holds
        /// any other value, the value is written and the entry writes
        /// nothing. To write a measured value that IS the range end, remove
        /// the tag's entries from this list.
        ///
        /// A value decoded from the bottom bucket below the minimum (a length
        /// shorter than the item's default, for a range that straddles zero)
        /// is stored as the minimum.
        ///
        /// **Decode semantics for the two IMAPB outcomes NOT carried here:**
        /// a wire integer in ST 1201.5's reserved-but-unrecognized
        /// special-value space (`DecodedImapb::ReservedSpecial`) or one that
        /// arithmetic-decodes outside the tag's `[min, max]`
        /// (`DecodedImapb::OutOfRange`) are both treated as producer
        /// non-conformance from this typed consumer's view: they are NOT
        /// pushed here, and the raw wire bytes are NOT preserved. Instead
        /// they are recorded in [`Self::field_errors`] as
        /// [`crate::error::KlvFieldError::OutOfRange`] — with a NaN value for
        /// `ReservedSpecial` (no arithmetic decode exists for a non-conformant
        /// bit pattern), or the raw arithmetic decode for `OutOfRange`. This differs from `unknown`/`patch()`, which
        /// preserve raw bytes verbatim for genuinely untyped tags — these
        /// tags ARE typed, so a malformed value is a decode error, not a
        /// pass-through.
        @[custom] pub imapb_specials: Vec<(u32, crate::klv::imapb::ImapbSpecial)>,

        /// Tags of the items that were sent with a zero length, which a
        /// receiver reads as "the value is unknown" (MISB ST 0107). A decode
        /// lists each such tag once and leaves the item's field unset; the
        /// encoder writes each listed item with a zero length at the item's
        /// place. A populated field wins over an entry. An entry for a tag that
        /// cannot be sent with a zero length writes nothing. Two rules of ST
        /// 0107 are the caller's, because the encoder sees one set: a
        /// zero-length item is meant only after the item was reported with a
        /// value, and a zero-length nested set or pack is discouraged.
        ///
        /// The items that cannot be sent with a zero length are the
        /// mandatory Items 1, 2 and 65 (a zero-length Item 2 or 65 is a
        /// field error) and the four multi-use Items 100, 101, 102 and 115
        /// (ST 0601.19 section 6.5: a zero-length occurrence of one adds
        /// nothing). A zero-length item of a tag the set does not define is
        /// kept in `unknown`. A sentinel or an IMAP special listed for the
        /// item wins over an entry too, but only one of the row's kind: a
        /// sentinel listed for an unsigned row decides nothing, and the item
        /// is written with a zero length. A field that holds empty bytes or an
        /// empty pack is written with a zero length as well, and a decode of
        /// that gives the unset field and an entry here: the bytes stay the
        /// same.
        ///
        /// A decode lists the tags in the wire order of their last
        /// occurrences. The encoder writes the same bytes whatever the order
        /// and however often a tag is listed, but records that differ only
        /// in the order compare unequal.
        ///
        /// The composite views and the CoT converters do not take a listed
        /// item as sent: a view that prefers it falls back as for an absent
        /// item. The MISMMS check reports a listed item the encoder writes
        /// as a zero-length item that satisfies no presence.
        @[custom] pub zero_length_tags: Vec<u32>,
    }
}

crate::binding_record! {
    /// One captured ST 0601 Item 102 (SDCC-FLP) occurrence, with its
    /// "Refined Source List" positional context (ST 0601.19 §8.102).
    ///
    /// Tag 102 is MULTI-INSTANCE (ST 0601.19 Table 1 "Multiples Allowed" =
    /// Yes): each occurrence's SDCC-FLP pack (MISB ST 1010.3, parsed by the
    /// ST 1010 SDCC-FLP decoder) refines the accuracy of the
    /// Local Set items that immediately precede it on the wire. This struct
    /// keeps the raw pack bytes rather than a parsed
    /// [`crate::klv::st1010::SdccFlp`] so a malformed or foreign-encoder
    /// pack still round-trips byte-exact even when the library cannot parse
    /// its interior — provided its declared matrix size fits the pack's own
    /// bytes (Parse Control plus the ST 1010 size bound); otherwise the
    /// occurrence is recorded as a
    /// [`crate::error::KlvFieldError::TruncatedField`] and not captured. The
    /// ordinary encoders write caller-supplied `sdcc_flps` bytes verbatim, so
    /// a pack whose matrix cannot fit is written and a decode then records
    /// that field error; the strict compliance encoder refuses it. An entry
    /// without bytes is not written (a multi-use item is never zero-length)
    /// and is not placed, so its rows link nothing; the strict compliance
    /// encoder refuses it.
    ///
    /// **Capture semantics (decode):** `preceding_tags` is the `N` wire-order
    /// item tags — known or unknown, but never another Tag 102 — immediately
    /// before this occurrence, where `N` is this pack's own parsed matrix
    /// size. There are fewer when the Local Set had fewer prior items, and
    /// when one of the `N` items before the pack was stepped over for a tag
    /// wider than 32 bits: that item cannot be named, so the rows are only
    /// the items after it. A zero-length Item 102 is "unknown" (ST 0107.5
    /// §6.3.4) and is not captured.
    ///
    /// **Items a pack may refine:** ST 0601.19 Table 1 allows 33 items in
    /// an SDCC pack: Items 5 to 9, 13 to 22, 50 to 52, 64, 75, 79, 80, 90 to
    /// 93, 96, 104, 113, 114 and 117 to 119. The ordinary decoders and
    /// encoders read and write a pack whatever its rows name; the strict
    /// compliance pair refuses one that refines any other item (Item 2,
    /// Item 65, a multi-use item, a tag the standard does not define),
    /// naming the first such row.
    ///
    /// **Encode:** each occurrence is written right after the items its
    /// `preceding_tags` name, in that order (ST 0601.19 §8.102.1). The rows
    /// of the packs, read in the list's order, say which item directly
    /// follows which; items linked that way form a block, written where the
    /// encoder would write the first of its items (the single-use fields
    /// are written in ascending tag order), and each pack follows the item
    /// of its last row. A block that holds a Segment or Amend occurrence
    /// (Item 100 or 101) is written where the encoder writes the first of
    /// them instead (a block with Item 2 stays first), so the occurrences
    /// of each of the two items keep the order of their list. So a set that
    /// came in any order, whose packs each follow the items they refine,
    /// keeps every pack with its rows after a decode and an encode, also
    /// when packs share items, and a set whose items are in the encoder's
    /// order is re-encoded with every pack where it was. Both hold for
    /// every pack that has rows and names no tag the set carries more than
    /// once (a pack of matrix size 0 names no item and is written after the
    /// typed fields). For a tag the set carries more than once (Item 100,
    /// 101 or 115, or an unknown tag) a row names the tag, not the item, so
    /// the encoder cannot know which occurrence a pack followed: a row
    /// takes the item its pack's other rows fit, or the first one no row
    /// has named, so the pack is written after the first item of that tag
    /// its other rows fit, which need not be the one it followed; such a set
    /// can also end with a pack that is not placed (no such tag is one a
    /// pack may refine: the strict compliance encoder refuses the record). For Items 100 and 101 that is
    /// only a matter of which occurrence a pack follows: their occurrences
    /// keep the order of their lists through a re-encode (above). For Item
    /// 115 and a repeated unknown tag a re-encode can also change the order
    /// of the occurrences, since the block that holds one is written where
    /// its first item belongs. A relay that must keep such a pack with its
    /// item forwards the original bytes, or patches them, which keeps every
    /// item where it is.
    ///
    /// **An occurrence that cannot be placed** is still written by the
    /// ordinary encoders, after the single-use typed fields, where 0.10.0
    /// wrote every occurrence; a decoder of that output takes the items
    /// before it there as its rows, so the pack then states accuracies for
    /// items it never refined, and the next encode keeps it with those
    /// rows. The strict compliance encoder refuses the record instead (and
    /// refuses a pack whose header ST 1010 does not define). An occurrence
    /// cannot be placed when `preceding_tags` is empty (except that a matrix
    /// of size 0, which refines nothing, is accepted by the strict encoder
    /// where it stands); when a named item is not written (its field is
    /// unset and no sentinel, special or zero-length entry is written for
    /// it) or is named more often than the record
    /// has items of that tag; when its rows contradict an occurrence before
    /// it in the list (another item already follows, or precedes, one of
    /// its items); when its rows would put an item before Item 2; when it
    /// has fewer rows than its matrix size and they are not the start of
    /// the set; and when the blocks would write the Segment or the Amend
    /// occurrences out of their lists' order and its rows would put two of
    /// them, or one and Item 2, into one block. Edit an item a pack refines and the pack, written after it,
    /// now refines the new value with the old value's accuracies: that is
    /// the caller's business.
    #[derive(Debug, Clone, PartialEq)]
    pub struct SdccFlpField {
        /// Wire-order item tags immediately preceding this occurrence (see
        /// struct doc for the capture rule). Empty for a matrix of size 0 or
        /// an occurrence no item precedes; fewer than the matrix size when
        /// fewer items precede it, or fewer since an item stepped over for
        /// its tag (legal, if degenerate, and not an error). In a caller-built
        /// record the encoders place the pack after EVERY named item, so the
        /// strict compliance encoder judges every entry, also entries beyond
        /// the pack's matrix size; a decode reads back the last N.
        pub preceding_tags: Vec<u32>,
        /// Raw SDCC-FLP pack bytes, exactly as they appeared on the wire —
        /// decode with the ST 1010 SDCC-FLP decoder.
        pub bytes: Vec<u8>,
    }
}

impl Default for UasDatalinkLs {
    fn default() -> Self {
        Self {
            universal_label: UniversalLabel::ST_0601_LS,
            declared_version: UniversalLabel::ST_0601_LS.st0601_version_byte(),
            mission_id: None,
            platform_tail_number: None,
            platform_designation: None,
            image_source_sensor: None,
            image_coordinate_system: None,
            platform_call_sign: None,
            uas_ls_version: None,
            timestamp_us: None,
            platform_heading_deg: None,
            platform_pitch_deg: None,
            platform_roll_deg: None,
            platform_true_airspeed: None,
            platform_indicated_airspeed: None,
            platform_pitch_full_deg: None,
            platform_roll_full_deg: None,
            miis_core_id: None,
            platform_angle_of_attack_deg: None,
            sensor_lat_deg: None,
            sensor_lon_deg: None,
            sensor_alt_m: None,
            sensor_ellipsoid_height_m: None,
            sensor_hfov_deg: None,
            sensor_vfov_deg: None,
            sensor_rel_az_deg: None,
            sensor_rel_el_deg: None,
            sensor_rel_roll_deg: None,
            slant_range_m: None,
            target_width_m: None,
            frame_center_lat_deg: None,
            frame_center_lon_deg: None,
            frame_center_elev_m: None,
            frame_center_ellipsoid_height_m: None,
            corner_lat_offset_p1_deg: None,
            corner_lon_offset_p1_deg: None,
            corner_lat_offset_p2_deg: None,
            corner_lon_offset_p2_deg: None,
            corner_lat_offset_p3_deg: None,
            corner_lon_offset_p3_deg: None,
            corner_lat_offset_p4_deg: None,
            corner_lon_offset_p4_deg: None,
            corner_lat_p1_deg: None,
            corner_lon_p1_deg: None,
            corner_lat_p2_deg: None,
            corner_lon_p2_deg: None,
            corner_lat_p3_deg: None,
            corner_lon_p3_deg: None,
            corner_lat_p4_deg: None,
            corner_lon_p4_deg: None,
            target_location_lat_deg: None,
            target_location_lon_deg: None,
            target_location_elev_m: None,
            target_track_gate_width_px: None,
            target_track_gate_height_px: None,
            target_error_ce90_m: None,
            target_error_le90_m: None,
            wind_direction_deg: None,
            wind_speed: None,
            static_pressure_mbar: None,
            density_altitude_m: None,
            differential_pressure_mbar: None,
            airfield_barometric_pressure_mbar: None,
            airfield_elevation_m: None,
            relative_humidity_pct: None,
            platform_vertical_speed: None,
            platform_sideslip_deg: None,
            platform_ground_speed: None,
            ground_range_m: None,
            platform_fuel_remaining_kg: None,
            platform_magnetic_heading_deg: None,
            platform_angle_of_attack_full_deg: None,
            platform_sideslip_full_deg: None,
            alternate_platform_lat_deg: None,
            alternate_platform_lon_deg: None,
            alternate_platform_alt_m: None,
            alternate_platform_heading_deg: None,
            alternate_platform_ellipsoid_height_m: None,
            sensor_north_velocity: None,
            sensor_east_velocity: None,
            target_width_extended_m: None,
            density_altitude_extended_m: None,
            sensor_ellipsoid_height_extended_m: None,
            alternate_platform_ellipsoid_height_extended_m: None,
            range_to_recovery_km: None,
            platform_course_angle_deg: None,
            altitude_agl_m: None,
            radar_altimeter_m: None,
            sensor_azimuth_rate_dps: None,
            sensor_elevation_rate_dps: None,
            sensor_roll_rate_dps: None,
            mi_storage_percent_full: None,
            transmission_frequency_mhz: None,
            zoom_percentage: None,
            time_airborne_s: None,
            propulsion_unit_speed_rpm: None,
            navsats_in_view: None,
            positioning_method_source: None,
            platform_status: None,
            sensor_control_mode: None,
            take_off_time_us: None,
            mi_storage_capacity_gb: None,
            leap_seconds: None,
            correction_offset_us: None,
            active_payloads: None,
            generic_flag_data: None,
            security_local_set: None,
            rvt: None,
            vmti: None,
            sar_mi_local_set: None,
            range_image_local_set: None,
            geo_registration_local_set: None,
            composite_imaging_local_set: None,
            segment_local_sets: Vec::new(),
            amend_local_sets: Vec::new(),
            outside_air_temp_c: None,
            weapon_load: None,
            weapon_fired: None,
            laser_prf_code: None,
            alternate_platform_name: None,
            event_start_time_us: None,
            stream_designator: None,
            operational_base: None,
            broadcast_source: None,
            target_id: None,
            communications_method: None,
            icing_detected: None,
            sensor_fov_name: None,
            operational_mode: None,
            image_horizon: None,
            control_commands: Vec::new(),
            control_command_verification: None,
            active_wavelengths: None,
            sensor_frame_rate: None,
            metadata_substream_id: None,
            country_codes: None,
            wavelengths_list: None,
            airbase_locations: None,
            payload_list: None,
            weapons_stores: None,
            waypoint_list: None,
            view_domain: None,
            sdcc_flps: Vec::new(),
            unknown: Vec::new(),
            field_errors: Vec::new(),
            sentinel_tags: Vec::new(),
            imapb_specials: Vec::new(),
            zero_length_tags: Vec::new(),
        }
    }
}

// ============================================================================
// Coded value enums (tags 34, 63, 77)
// ============================================================================

/// Item 34: Icing Detected (ST 0601.19 §8.34) — flag for icing detected at
/// the aircraft location, sensed by a vibrating-probe ice detector.
///
/// | Code | Meaning |
/// |---:|---|
/// | 0 | `DetectorOff` |
/// | 1 | `NoIcingDetected` |
/// | 2 | `IcingDetected` |
/// | other | `Other(code)` — wire-unknown, round-trips byte-exact |
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IcingDetected {
    DetectorOff,
    NoIcingDetected,
    IcingDetected,
    /// Wire-unknown codepoint; round-trips byte-exact through encode.
    Other(u8),
}

impl IcingDetected {
    /// Every variant, unit variants in declaration order plus one
    /// representative `Other`. Binding crates iterate this at test time to
    /// prove their mirrors cover every variant (they cannot `match`
    /// exhaustively across the crate boundary — `#[non_exhaustive]`).
    /// Completeness is pinned by the wildcard-free `match` in this
    /// module's `variant_inventory` tests.
    ///
    /// The `Other` payload here is an ARBITRARY representative, chosen only
    /// to be outside the mapped range so it round-trips; it carries no
    /// meaning and callers must not treat it as a sentinel value.
    pub const ALL: &'static [Self] = &[
        Self::DetectorOff,
        Self::NoIcingDetected,
        Self::IcingDetected,
        Self::Other(0xFF),
    ];

    crate::klv::wire_codepoints! {
        from_wire, to_wire, Other, "ST 0601.19 §8.34";
        0 => DetectorOff,
        1 => NoIcingDetected,
        2 => IcingDetected,
    }
}

/// Item 63: Sensor Field of View Name (ST 0601.19 §8.63) — indicates the
/// Motion Imagery sensor's current lens type / FOV preset.
///
/// | Code | Meaning |
/// |---:|---|
/// | 0 | `Ultranarrow` |
/// | 1 | `Narrow` |
/// | 2 | `Medium` |
/// | 3 | `Wide` |
/// | 4 | `Ultrawide` |
/// | 5 | `NarrowMedium` |
/// | 6 | `TwoXUltranarrow` |
/// | 7 | `FourXUltranarrow` |
/// | 8 | `ContinuousZoom` |
/// | other | `Other(code)` — wire-unknown, round-trips byte-exact |
///
/// **Spec discrepancy:** the item's own definition table (§8.63) caps the
/// KLV range at `[0, 7]`, but the Details subsection's worked table — ST
/// 0601.19 §8.63.1 Table 4 — lists a 9th codepoint, `8` = "Continuous
/// Zoom". Modeled per Table 4 since it is the more complete of the two
/// spec tables and real-world encoders emit it.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorFovName {
    Ultranarrow,
    Narrow,
    Medium,
    Wide,
    Ultrawide,
    NarrowMedium,
    TwoXUltranarrow,
    FourXUltranarrow,
    ContinuousZoom,
    /// Wire-unknown codepoint; round-trips byte-exact through encode.
    Other(u8),
}

impl SensorFovName {
    /// Every variant, unit variants in declaration order plus one
    /// representative `Other`. Binding crates iterate this at test time to
    /// prove their mirrors cover every variant (they cannot `match`
    /// exhaustively across the crate boundary — `#[non_exhaustive]`).
    /// Completeness is pinned by the wildcard-free `match` in this
    /// module's `variant_inventory` tests.
    ///
    /// The `Other` payload here is an ARBITRARY representative, chosen only
    /// to be outside the mapped range so it round-trips; it carries no
    /// meaning and callers must not treat it as a sentinel value.
    pub const ALL: &'static [Self] = &[
        Self::Ultranarrow,
        Self::Narrow,
        Self::Medium,
        Self::Wide,
        Self::Ultrawide,
        Self::NarrowMedium,
        Self::TwoXUltranarrow,
        Self::FourXUltranarrow,
        Self::ContinuousZoom,
        Self::Other(0xFF),
    ];

    crate::klv::wire_codepoints! {
        from_wire, to_wire, Other, "ST 0601.19 §8.63";
        0 => Ultranarrow,
        1 => Narrow,
        2 => Medium,
        3 => Wide,
        4 => Ultrawide,
        5 => NarrowMedium,
        6 => TwoXUltranarrow,
        7 => FourXUltranarrow,
        8 => ContinuousZoom,
    }
}

/// Item 77: Operational Mode (ST 0601.19 §8.77) — indicates the mode of
/// operations of the event portrayed in the Motion Imagery, per the
/// §8.77.1 Table 5 enumeration.
///
/// | Code | Meaning |
/// |---:|---|
/// | 0 | `OtherMode` |
/// | 1 | `Operational` |
/// | 2 | `Training` |
/// | 3 | `Exercise` |
/// | 4 | `Maintenance` |
/// | 5 | `Test` |
/// | other | `Other(code)` — wire-unknown, round-trips byte-exact |
///
/// Spec code `0` is named "Other" in Table 5; this crate names it
/// `OtherMode` to avoid colliding with the catch-all `Other(code)`
/// fallback arm above.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationalMode {
    OtherMode,
    Operational,
    Training,
    Exercise,
    Maintenance,
    Test,
    /// Wire-unknown codepoint; round-trips byte-exact through encode.
    Other(u8),
}

impl OperationalMode {
    /// Every variant, unit variants in declaration order plus one
    /// representative `Other`. Binding crates iterate this at test time to
    /// prove their mirrors cover every variant (they cannot `match`
    /// exhaustively across the crate boundary — `#[non_exhaustive]`).
    /// Completeness is pinned by the wildcard-free `match` in this
    /// module's `variant_inventory` tests.
    ///
    /// The `Other` payload here is an ARBITRARY representative, chosen only
    /// to be outside the mapped range so it round-trips; it carries no
    /// meaning and callers must not treat it as a sentinel value.
    pub const ALL: &'static [Self] = &[
        Self::OtherMode,
        Self::Operational,
        Self::Training,
        Self::Exercise,
        Self::Maintenance,
        Self::Test,
        Self::Other(0xFF),
    ];

    crate::klv::wire_codepoints! {
        from_wire, to_wire, Other, "ST 0601.19 §8.77";
        0 => OtherMode,
        1 => Operational,
        2 => Training,
        3 => Exercise,
        4 => Maintenance,
        5 => Test,
    }
}

/// Item 125: Platform Status (ST 0601.19 §8.125) — indicates the
/// operational status of the platform.
///
/// | Code | Meaning |
/// |---:|---|
/// | 0 | `Active` |
/// | 1 | `PreFlight` |
/// | 2 | `PreFlightTaxiing` |
/// | 3 | `RunUp` |
/// | 4 | `TakeOff` |
/// | 5 | `Ingress` |
/// | 6 | `ManualOperation` |
/// | 7 | `AutomatedOrbit` |
/// | 8 | `Transitioning` |
/// | 9 | `Egress` |
/// | 10 | `Landing` |
/// | 11 | `LandedTaxiing` |
/// | 12 | `LandedParked` |
/// | other | `Other(code)` — wire-unknown, round-trips byte-exact |
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformStatus {
    Active,
    PreFlight,
    PreFlightTaxiing,
    RunUp,
    TakeOff,
    Ingress,
    ManualOperation,
    AutomatedOrbit,
    Transitioning,
    Egress,
    Landing,
    LandedTaxiing,
    LandedParked,
    /// Wire-unknown codepoint; round-trips byte-exact through encode.
    Other(u8),
}

impl PlatformStatus {
    /// Every variant, unit variants in declaration order plus one
    /// representative `Other`. Binding crates iterate this at test time to
    /// prove their mirrors cover every variant (they cannot `match`
    /// exhaustively across the crate boundary — `#[non_exhaustive]`).
    /// Completeness is pinned by the wildcard-free `match` in this
    /// module's `variant_inventory` tests.
    ///
    /// The `Other` payload here is an ARBITRARY representative, chosen only
    /// to be outside the mapped range so it round-trips; it carries no
    /// meaning and callers must not treat it as a sentinel value.
    pub const ALL: &'static [Self] = &[
        Self::Active,
        Self::PreFlight,
        Self::PreFlightTaxiing,
        Self::RunUp,
        Self::TakeOff,
        Self::Ingress,
        Self::ManualOperation,
        Self::AutomatedOrbit,
        Self::Transitioning,
        Self::Egress,
        Self::Landing,
        Self::LandedTaxiing,
        Self::LandedParked,
        Self::Other(0xFF),
    ];

    crate::klv::wire_codepoints! {
        from_wire, to_wire, Other, "ST 0601.19 §8.125";
        0 => Active,
        1 => PreFlight,
        2 => PreFlightTaxiing,
        3 => RunUp,
        4 => TakeOff,
        5 => Ingress,
        6 => ManualOperation,
        7 => AutomatedOrbit,
        8 => Transitioning,
        9 => Egress,
        10 => Landing,
        11 => LandedTaxiing,
        12 => LandedParked,
    }
}

/// Item 126: Sensor Control Mode (ST 0601.19 §8.126) — indicates what is
/// currently controlling the sensor.
///
/// | Code | Meaning |
/// |---:|---|
/// | 0 | `Off` |
/// | 1 | `HomePosition` |
/// | 2 | `Uncontrolled` |
/// | 3 | `ManualControl` |
/// | 4 | `Calibrating` |
/// | 5 | `AutoHoldingPosition` |
/// | 6 | `AutoTracking` |
/// | other | `Other(code)` — wire-unknown, round-trips byte-exact |
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SensorControlMode {
    Off,
    HomePosition,
    Uncontrolled,
    ManualControl,
    Calibrating,
    AutoHoldingPosition,
    AutoTracking,
    /// Wire-unknown codepoint; round-trips byte-exact through encode.
    Other(u8),
}

impl SensorControlMode {
    /// Every variant, unit variants in declaration order plus one
    /// representative `Other`. Binding crates iterate this at test time to
    /// prove their mirrors cover every variant (they cannot `match`
    /// exhaustively across the crate boundary — `#[non_exhaustive]`).
    /// Completeness is pinned by the wildcard-free `match` in this
    /// module's `variant_inventory` tests.
    ///
    /// The `Other` payload here is an ARBITRARY representative, chosen only
    /// to be outside the mapped range so it round-trips; it carries no
    /// meaning and callers must not treat it as a sentinel value.
    pub const ALL: &'static [Self] = &[
        Self::Off,
        Self::HomePosition,
        Self::Uncontrolled,
        Self::ManualControl,
        Self::Calibrating,
        Self::AutoHoldingPosition,
        Self::AutoTracking,
        Self::Other(0xFF),
    ];

    crate::klv::wire_codepoints! {
        from_wire, to_wire, Other, "ST 0601.19 §8.126";
        0 => Off,
        1 => HomePosition,
        2 => Uncontrolled,
        3 => ManualControl,
        4 => Calibrating,
        5 => AutoHoldingPosition,
        6 => AutoTracking,
    }
}

/// What the `encode*` entry points do when a ranged value falls outside
/// its ST 0601 mapped range.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutOfRangePolicy {
    /// Reject the record with [`crate::error::KlvEncodeError::OutOfRange`] (default).
    #[default]
    Error,
    /// Emit the tag's spec-defined "Out of Range" special value instead of
    /// erroring — ST 0601.19 §7.5 / requirement ST 0601.13-27 (`0x8000` /
    /// `0x80000000` for 2-/4-byte signed mappings). Applies to the tags
    /// whose INT_MIN sentinel means Out of Range (Tags 6, 7, 50, 51, 52,
    /// 79, 80, 90–93 — see
    /// [`st0601_sentinel_meaning`][crate::klv::st0601::st0601_sentinel_meaning]),
    /// all of which are modeled as encodable [`UasDatalinkLs`] fields. Any
    /// non-finite input still returns
    /// [`crate::error::KlvEncodeError::OutOfRange`].
    Indicator,
}

#[must_use]
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncodeConfig {
    pub universal_label: UniversalLabel,
    /// Version byte to use for Tag 65 if the struct's `uas_ls_version` is None.
    pub version: u8,
    /// Policy for ranged values that fall outside their ST 0601 mapped range.
    pub out_of_range_policy: OutOfRangePolicy,
}

impl Default for EncodeConfig {
    fn default() -> Self {
        Self {
            universal_label: UniversalLabel::ST_0601_LS,
            // Tag 65 ("UAS Datalink LS Version Number") encodes the
            // document revision the codebase conforms to: ST 0601.19 = 19.
            // Decoupled from `UL.version_byte()` because the canonical UL
            // per ST 0601.19 §6.2 has byte 13 = 0x00, which is not the
            // ST 0601 version number.
            version: 19,
            out_of_range_policy: OutOfRangePolicy::Error,
        }
    }
}

// ============================================================================
// Composite types
// ============================================================================

/// A position from a composite view ([`UasDatalinkLs::sensor_position`],
/// [`UasDatalinkLs::frame_center`]): `alt_m` is in the datum that view's
/// `_datum` accessor names, the ellipsoid or mean sea level.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeoPoint {
    pub lat_deg: f64,
    pub lon_deg: f64,
    pub alt_m: f64,
}

/// The vertical datum of a composite view's `alt_m`: which kind of item the
/// view took the height from.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AltitudeDatum {
    /// Height above the WGS 84 ellipsoid (Items 75, 78, 104).
    Hae,
    /// Height above mean sea level (Items 15, 25).
    Msl,
}

impl AltitudeDatum {
    fn of(tag: u32) -> Self {
        if tag == 15 || tag == 25 {
            Self::Msl
        } else {
            Self::Hae
        }
    }
}

/// What a view's chain of items, most preferred first, gives.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ViewItem {
    /// The first item that holds a value.
    Value { tag: u32, value: f64 },
    /// An item before any value was sent as "no value": the view has none.
    SentAsNoValue { tag: u32 },
    /// No item of the chain is on the record.
    Absent,
}

impl ViewItem {
    fn value(self) -> Option<f64> {
        match self {
            Self::Value { value, .. } => Some(value),
            _ => None,
        }
    }

    fn datum(self) -> Option<AltitudeDatum> {
        match self {
            Self::Value { tag, .. } => Some(AltitudeDatum::of(tag)),
            _ => None,
        }
    }
}

/// A corner longitude `frame centre + offset` folded into (-180, 180]. A
/// sum already inside is returned as it is (folding it would cost an ulp),
/// and so is a non-finite one. `f64::rem_euclid` is not in `core`.
fn wrap_lon_deg(x: f64) -> f64 {
    if !x.is_finite() || (x > -180.0 && x <= 180.0) {
        return x;
    }
    let r = (x + 180.0) % 360.0;
    let w = if r < 0.0 { r + 360.0 } else { r } - 180.0;
    if w == -180.0 { 180.0 } else { w }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Attitude {
    pub heading_deg: f64,
    pub pitch_deg: f64,
    pub roll_deg: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FieldOfView {
    pub horizontal_deg: f64,
    pub vertical_deg: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Corners {
    /// (lat, lon); upper-left looking forward.
    pub p1: (f64, f64),
    pub p2: (f64, f64),
    pub p3: (f64, f64),
    pub p4: (f64, f64),
}

/// The composite views. Each component comes from the first item of its
/// chain that holds a value, most preferred first: the full-range Items
/// 90 / 91 before 6 / 7, the ellipsoid heights 104 then 75 before the MSL
/// Item 15, the frame centre's 78 before 25, each corner's full-range pair
/// (Items 82 to 89) before the frame centre plus that corner's offsets
/// (Items 26 to 33). An item sent as "no value" (a sentinel, or an IMAPB
/// special: see [`UasDatalinkLs::sentinel_tags`] and
/// [`UasDatalinkLs::imapb_specials`]) ends its chain: the view is `None`,
/// it does not fall back to a less preferred item. That includes an item
/// sent as an overflow signal, whose field holds the range end beside its
/// entry: the view is `None` while the field holds a number (Item 104 in
/// [`UasDatalinkLs::sensor_position`]). An item sent with a zero length
/// ([`UasDatalinkLs::zero_length_tags`]) does not end its chain: it goes on
/// past it. An offset corner's longitude is
/// folded into (-180, 180].
impl UasDatalinkLs {
    /// `true` when the encoder writes `tag`'s sentinel or IMAPB special,
    /// not a value: the encoder's own rule, so a view and a decode of the
    /// encoder's output agree on what was sent as "no value".
    fn sent_as_no_value(&self, tag: u32) -> bool {
        u8::try_from(tag).is_ok_and(|tag| super::encode::is_signalled(self, tag))
    }

    fn view_item(&self, chain: &[(u32, Option<f64>)]) -> ViewItem {
        for &(tag, value) in chain {
            if self.sent_as_no_value(tag) {
                return ViewItem::SentAsNoValue { tag };
            }
            if let Some(value) = value {
                return ViewItem::Value { tag, value };
            }
        }
        ViewItem::Absent
    }

    /// The sensor's height: Item 104, then 75 (ellipsoid), then 15 (MSL).
    pub(crate) fn sensor_height_item(&self) -> ViewItem {
        self.view_item(&[
            (104, self.sensor_ellipsoid_height_extended_m),
            (75, self.sensor_ellipsoid_height_m),
            (15, self.sensor_alt_m),
        ])
    }

    /// The frame centre's height: Item 78 (ellipsoid), then 25 (MSL).
    pub(crate) fn frame_center_height_item(&self) -> ViewItem {
        self.view_item(&[
            (78, self.frame_center_ellipsoid_height_m),
            (25, self.frame_center_elev_m),
        ])
    }

    /// Sensor latitude and longitude (Items 13, 14) with the first height
    /// of Items 104, 75, 15; [`Self::sensor_position_datum`] says which
    /// datum `alt_m` is in. An Item 104 sent as an overflow signal is sent
    /// with no value: the view is `None`, although
    /// [`Self::sensor_ellipsoid_height_extended_m`] then holds the range
    /// end (see [`Self::imapb_specials`]).
    pub fn sensor_position(&self) -> Option<GeoPoint> {
        Some(GeoPoint {
            lat_deg: self.sensor_lat_deg?,
            lon_deg: self.sensor_lon_deg?,
            alt_m: self.sensor_height_item().value()?,
        })
    }

    /// The datum of [`Self::sensor_position`]'s `alt_m`; `None` exactly
    /// when that view is `None`.
    pub fn sensor_position_datum(&self) -> Option<AltitudeDatum> {
        self.sensor_position()?;
        self.sensor_height_item().datum()
    }

    pub fn sensor_attitude(&self) -> Option<Attitude> {
        Some(Attitude {
            heading_deg: self.sensor_rel_az_deg?,
            pitch_deg: self.sensor_rel_el_deg?,
            roll_deg: self.sensor_rel_roll_deg?,
        })
    }

    pub fn sensor_fov(&self) -> Option<FieldOfView> {
        Some(FieldOfView {
            horizontal_deg: self.sensor_hfov_deg?,
            vertical_deg: self.sensor_vfov_deg?,
        })
    }

    /// Platform heading (Item 5) with pitch and roll from the full-range
    /// Items 90 / 91, else Items 6 / 7.
    pub fn platform_attitude(&self) -> Option<Attitude> {
        Some(Attitude {
            heading_deg: self.platform_heading_deg?,
            pitch_deg: self
                .view_item(&[
                    (90, self.platform_pitch_full_deg),
                    (6, self.platform_pitch_deg),
                ])
                .value()?,
            roll_deg: self
                .view_item(&[
                    (91, self.platform_roll_full_deg),
                    (7, self.platform_roll_deg),
                ])
                .value()?,
        })
    }

    /// Frame centre latitude and longitude (Items 23, 24) with the first
    /// height of Items 78, 25; [`Self::frame_center_datum`] says which
    /// datum `alt_m` is in.
    pub fn frame_center(&self) -> Option<GeoPoint> {
        Some(GeoPoint {
            lat_deg: self.frame_center_lat_deg?,
            lon_deg: self.frame_center_lon_deg?,
            alt_m: self.frame_center_height_item().value()?,
        })
    }

    /// The datum of [`Self::frame_center`]'s `alt_m`; `None` exactly when
    /// that view is `None`.
    pub fn frame_center_datum(&self) -> Option<AltitudeDatum> {
        self.frame_center()?;
        self.frame_center_height_item().datum()
    }

    /// The four corners, each on its own: its full-range pair (Items 82 to
    /// 89) when both are on the record, else the frame centre plus its
    /// offsets (Items 26 to 33). A full-range item sent as "no value"
    /// (Off-Earth) ends that corner, and so the view.
    ///
    /// The pair decides: a corner with only one of its two full-range
    /// items takes BOTH coordinates from the frame centre and the offsets,
    /// and the one full-range item is not used. This is a choice: ST
    /// 0601.8-16 ("shall use the full-range representation and ignore the
    /// range-restricted representation when both exist") could also be
    /// read per item, taking each coordinate from its own item.
    pub fn corners(&self) -> Option<Corners> {
        let point =
            |lat_tag: u32, full: (Option<f64>, Option<f64>), offset: (Option<f64>, Option<f64>)| {
                if self.sent_as_no_value(lat_tag) || self.sent_as_no_value(lat_tag + 1) {
                    return None;
                }
                if let (Some(lat), Some(lon)) = full {
                    return Some((lat, lon));
                }
                Some((
                    self.frame_center_lat_deg? + offset.0?,
                    wrap_lon_deg(self.frame_center_lon_deg? + offset.1?),
                ))
            };
        Some(Corners {
            p1: point(
                82,
                (self.corner_lat_p1_deg, self.corner_lon_p1_deg),
                (self.corner_lat_offset_p1_deg, self.corner_lon_offset_p1_deg),
            )?,
            p2: point(
                84,
                (self.corner_lat_p2_deg, self.corner_lon_p2_deg),
                (self.corner_lat_offset_p2_deg, self.corner_lon_offset_p2_deg),
            )?,
            p3: point(
                86,
                (self.corner_lat_p3_deg, self.corner_lon_p3_deg),
                (self.corner_lat_offset_p3_deg, self.corner_lon_offset_p3_deg),
            )?,
            p4: point(
                88,
                (self.corner_lat_p4_deg, self.corner_lon_p4_deg),
                (self.corner_lat_offset_p4_deg, self.corner_lon_offset_p4_deg),
            )?,
        })
    }
}

#[cfg(test)]
mod variant_inventory {
    //! Exhaustiveness for this module's wire-code enums. See
    //! [`crate::klv::inventory_test`] for what the generated test pins and why
    //! the compile-time half can only live inside tst-core.
    use super::*;
    use crate::klv::inventory_test;

    inventory_test!(
        icing_detected_all_is_complete_and_round_trips,
        IcingDetected,
        [
            IcingDetected::DetectorOff,
            IcingDetected::NoIcingDetected,
            IcingDetected::IcingDetected,
            IcingDetected::Other(_),
        ]
    );
    inventory_test!(
        sensor_fov_name_all_is_complete_and_round_trips,
        SensorFovName,
        [
            SensorFovName::Ultranarrow,
            SensorFovName::Narrow,
            SensorFovName::Medium,
            SensorFovName::Wide,
            SensorFovName::Ultrawide,
            SensorFovName::NarrowMedium,
            SensorFovName::TwoXUltranarrow,
            SensorFovName::FourXUltranarrow,
            SensorFovName::ContinuousZoom,
            SensorFovName::Other(_),
        ]
    );
    inventory_test!(
        operational_mode_all_is_complete_and_round_trips,
        OperationalMode,
        [
            OperationalMode::OtherMode,
            OperationalMode::Operational,
            OperationalMode::Training,
            OperationalMode::Exercise,
            OperationalMode::Maintenance,
            OperationalMode::Test,
            OperationalMode::Other(_),
        ]
    );
    inventory_test!(
        platform_status_all_is_complete_and_round_trips,
        PlatformStatus,
        [
            PlatformStatus::Active,
            PlatformStatus::PreFlight,
            PlatformStatus::PreFlightTaxiing,
            PlatformStatus::RunUp,
            PlatformStatus::TakeOff,
            PlatformStatus::Ingress,
            PlatformStatus::ManualOperation,
            PlatformStatus::AutomatedOrbit,
            PlatformStatus::Transitioning,
            PlatformStatus::Egress,
            PlatformStatus::Landing,
            PlatformStatus::LandedTaxiing,
            PlatformStatus::LandedParked,
            PlatformStatus::Other(_),
        ]
    );
    inventory_test!(
        sensor_control_mode_all_is_complete_and_round_trips,
        SensorControlMode,
        [
            SensorControlMode::Off,
            SensorControlMode::HomePosition,
            SensorControlMode::Uncontrolled,
            SensorControlMode::ManualControl,
            SensorControlMode::Calibrating,
            SensorControlMode::AutoHoldingPosition,
            SensorControlMode::AutoTracking,
            SensorControlMode::Other(_),
        ]
    );
}
