//! ECU-patch broadcast telemetry: frame layouts + decoding.
//!
//! Our MerpMod fork runs `CustomCanService()` on a 1 ms tick: TX
//! mailboxes fire on their own rate timers and DataTap slots copy RAM
//! variables (u8 or scaled float) straight into CAN payload bytes. This
//! is a push model — the ECU streams hot parameters with no request,
//! so the host ingest path never pays an ISO-TP round trip.
//!
//! The layouts below mirror `tables/CustomCanTables.c` in the fork
//! (A2TBAM16 build). Payload encoding follows the firmware's mailbox
//! writes on the SH7058: **big-endian**, floats are raw IEEE-754 f32
//! when DataTap typeOut is dtFloat, otherwise single u8 cells.
//! Units are whatever the firmware variable holds (validated on the
//! bench against the A8-side equivalents of the same RAM variables).

/// One decoded value: engineering name + f64 value.
pub type DecodedField = (&'static str, f64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    /// raw big-endian IEEE-754 f32 (4 bytes)
    F32,
    /// single byte cell (firmware u8 / float truncated to u8)
    U8,
}

#[derive(Debug, Clone, Copy)]
pub struct BroadcastField {
    pub name: &'static str,
    /// byte offset in the CAN payload
    pub pos: usize,
    pub kind: FieldKind,
    pub unit: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct BroadcastMsg {
    /// CAN id the firmware mailbox transmits
    pub id: u32,
    pub dlc: usize,
    pub fields: &'static [BroadcastField],
}

/// A2TBAM16 (08 USDM Legacy GT 5MT, MerpMod Switch_Debug build).
/// `0x640`: `BBBB FFFF` — boost pressure f32, fuel-pressure delta f32.
/// `0x641`: `cifo exxx` — CLT u8, IAT u8, fuel temp u8, ethanol %, then
/// wideband lambda f32 @4.
pub fn layout_a2tbam16() -> &'static [BroadcastMsg] {
    &[
        BroadcastMsg {
            id: 0x640,
            dlc: 8,
            fields: &[
                BroadcastField {
                    name: "BC Manifold Rel Pressure",
                    pos: 0,
                    kind: FieldKind::F32,
                    unit: "",
                },
                BroadcastField {
                    name: "BC Fuel Press Delta",
                    pos: 4,
                    kind: FieldKind::F32,
                    unit: "",
                },
            ],
        },
        BroadcastMsg {
            id: 0x641,
            dlc: 8,
            fields: &[
                BroadcastField {
                    name: "BC Coolant Temp",
                    pos: 0,
                    kind: FieldKind::U8,
                    unit: "",
                },
                BroadcastField {
                    name: "BC Intake Air Temp",
                    pos: 1,
                    kind: FieldKind::U8,
                    unit: "",
                },
                BroadcastField {
                    name: "BC Fuel Temp",
                    pos: 2,
                    kind: FieldKind::U8,
                    unit: "",
                },
                BroadcastField {
                    name: "BC Ethanol",
                    pos: 3,
                    kind: FieldKind::U8,
                    unit: "%",
                },
                BroadcastField {
                    name: "BC Wideband Lambda",
                    pos: 4,
                    kind: FieldKind::F32,
                    unit: "",
                },
            ],
        },
    ]
}

/// The "master" message of a layout: the one whose arrival marks a new
/// sample tick (all messages in a layout share the same firmware rate
/// in current builds; the master is the first).
pub fn master_id(layout: &[BroadcastMsg]) -> u32 {
    layout.first().map(|m| m.id).unwrap_or(0)
}

/// Decode one broadcast frame against its message layout.
/// Malformed/short frames decode only the fields that fit.
pub fn decode(msg: &BroadcastMsg, data: &[u8]) -> Vec<DecodedField> {
    let mut out = Vec::with_capacity(msg.fields.len());
    for f in msg.fields {
        let v = match f.kind {
            FieldKind::U8 => data.get(f.pos).copied().map(|b| b as f64),
            FieldKind::F32 => data
                .get(f.pos..f.pos + 4)
                .and_then(|b| TryInto::<[u8; 4]>::try_into(b).ok())
                .map(|b| {
                    let v = f32::from_bits(u32::from_be_bytes(b));
                    // firmware/ECU oddities (NaN/inf) become no-data
                    if v.is_finite() { v as f64 } else { f64::NAN }
                }),
        };
        if let Some(v) = v {
            out.push((f.name, v));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_f32_big_endian_and_u8_cells() {
        let layout = layout_a2tbam16();
        // 0x640: boost 48.5f BE = 42 42 00 00 ; delta 300.0f = 43 96 00 00
        let m0 = &layout[0];
        let bytes = [0x42, 0x42, 0x00, 0x00, 0x43, 0x96, 0x00, 0x00];
        let d = decode(m0, &bytes);
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].0, "BC Manifold Rel Pressure");
        assert!((d[0].1 - 48.5).abs() < 1e-3);
        assert!((d[1].1 - 300.0).abs() < 1e-3);
        // 0x641: temps + ethanol + lambda 0.875f = 3F 60 00 00
        let m1 = &layout[1];
        let bytes = [90, 40, 35, 85, 0x3F, 0x60, 0x00, 0x00];
        let d = decode(m1, &bytes);
        assert_eq!(d.len(), 5);
        assert_eq!(d[0].1, 90.0);
        assert_eq!(d[3].0, "BC Ethanol");
        assert_eq!(d[3].1, 85.0);
        assert!((d[4].1 - 0.875).abs() < 1e-6);
    }

    #[test]
    fn short_frame_decodes_only_fitting_fields() {
        let m = &layout_a2tbam16()[1];
        let d = decode(m, &[90, 40, 35]);
        assert_eq!(d.len(), 3);
    }

    #[test]
    fn non_finite_float_becomes_nan() {
        let m = &layout_a2tbam16()[0];
        let d = decode(m, &[0x7F, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]);
        assert!(d[0].1.is_nan());
    }

    #[test]
    fn master_is_first_message() {
        assert_eq!(master_id(layout_a2tbam16()), 0x640);
    }
}
