// SPDX-License-Identifier: AGPL-3.0-or-later
// PyRRhic references and adaptations. Original work by Shamit Som.
// Copyright (C) 2020, 2021 Shamit Som <shamitsom@gmail.com>
// Rust integration by RLiveTuner contributors, first recorded 2026-10-26.
// Modified work distributed WITHOUT ANY WARRANTY. See LICENSE and THIRD_PARTY.md.

//! Physical-layer abstraction over the bus. Port of PyRRhic's phy
//! interface (`pyrrhic/comms/phy/`), simplified to the CAN-era path.

use rt_core::error::Result;

/// One bus message. For raw-frame PHYs (mock CAN), `data` is a single
/// 8-byte CAN frame still carrying its PCI. For reassembling PHYs
/// (Openport firmware does ISO-TP for us), `data` is the full
/// PCI-stripped SSM message (service byte first) and may exceed 8 bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct CanFrame {
    pub id: u32,
    pub data: Vec<u8>,
}

/// True when frames still need ISO-TP reassembly (mock/raw PHYs).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Framing {
    RawFrames,
    Reassembled,
}

/// The wire a PHY talks over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Can,
    KLine,
}

/// What a flash kernel needs of a K-Line channel, besides SSM messages.
pub trait KLine {
    /// Change the speed, and drop what arrived at the old one.
    fn set_baud(&mut self, baud: u32) -> Result<()>;
    /// Send one kernel message, `BE EF <len16> ..`. The PHY adds the sum.
    fn send_kernel(&mut self, sdu: &[u8]) -> Result<()>;
    /// The next kernel message with a good sum, without that sum. A message
    /// that is not complete yet stays queued for the next call.
    fn recv_kernel(&mut self, timeout_ms: u32) -> Option<Vec<u8>>;
}

pub trait Phy: Send + std::any::Any {
    /// The wire in use now.
    fn transport(&self) -> Transport {
        Transport::Can
    }
    /// Use the other wire from now on. False if there is none.
    fn set_transport(&mut self, _transport: Transport) -> Result<bool> {
        Ok(false)
    }
    /// The K-Line channel, while it is the wire in use.
    fn kline(&mut self) -> Option<&mut dyn KLine> {
        None
    }
    /// Physical engine diagnostics over an initialized ISO15765 channel.
    fn supports_vehicle_info(&self) -> bool {
        false
    }

    fn initialize(&mut self) -> Result<()>;
    fn terminate(&mut self);
    /// Framing mode this PHY delivers.
    fn framing(&self) -> Framing;
    /// Read up to `num_msgs` messages (frames for RawFrames, full
    /// messages for Reassembled), waiting at most `timeout_ms`.
    fn read(&mut self, num_msgs: usize, timeout_ms: u32) -> Vec<CanFrame>;
    /// Send one SSM request. `payload` includes the service byte;
    /// segmentation is the PHY's job.
    fn write(&mut self, can_id: u32, payload: &[u8], timeout_ms: u32) -> Result<()>;
    fn clear_buffers(&mut self);
    /// In-process simulation only. Physical PHYs have no stored diagnostic
    /// backend and this hook must never transmit anything.
    fn diagnostic_fixture(&mut self) -> Option<&mut crate::diagnostics::DiagnosticFixture> {
        None
    }
    /// Start receiving these CAN ids as raw frames, outside the
    /// request/response path (ECU-patch broadcast telemetry). OpenPort
    /// opens a second raw-CAN channel with receive filters; raw frames
    /// then arrive via `take_raw` and survive `clear_buffers`.
    /// Ok(true) = this PHY can actually deliver them.
    fn enable_broadcast(&mut self, _ids: &[u32]) -> Result<bool> {
        Ok(false)
    }
    /// Drain raw (non-ISO-TP) frames seen since the last call.
    fn take_raw(&mut self) -> Vec<CanFrame> {
        Vec::new()
    }
    /// Adapter-measured supply voltage at the VBAT pin, in millivolts.
    /// OpenPort answers this out-of-band (AT pin-16 read); it is the
    /// same sensor behind FastECU's "Battery:" readout, which calls the
    /// Tactrix J2534 `READ_VBATT` ioctl (J2534_tactrix_win.h: `#define
    /// READ_VBATT 0x03`). Adapters that cannot measure it return None.
    fn battery_mv(&mut self) -> Option<u32> {
        None
    }
    /// Typed, allowlisted v2 selector on the telemetry CAN mailbox.
    fn send_push_v2(&mut self, _frame: [u8; 8]) -> Result<()> {
        Err(rt_core::error::Error::Config(
            "dynamic push v2 TX unavailable".into(),
        ))
    }
    /// True when this PHY can actually run the DensoCAN bootloader
    /// handshake (raw extended-id CAN TX/RX). Checked before ANY
    /// backup traffic is considered; must never touch the bus itself.
    fn supports_bl_handshake(&self) -> bool {
        false
    }
    /// Transmit one 8-byte payload as a raw CAN frame with an extended
    /// (29-bit) identifier — DensoCAN bootloader phase frames only
    /// (e.g. id 0x000FFFFE). Unsupported PHYs return Err, send nothing.
    fn send_bl_frame(&mut self, _id: u32, _data: &[u8; 8]) -> Result<()> {
        Err(rt_core::error::Error::Config(
            "bootloader raw CAN TX unavailable".into(),
        ))
    }
    /// Subscribe the raw CAN channel to bootloader-phase replies while
    /// `on` (frames then arrive through `take_raw`); `off` removes the
    /// subscription and leaves any telemetry filters as they were.
    fn set_bl_capture(&mut self, _on: bool) -> Result<()> {
        Err(rt_core::error::Error::Config(
            "bootloader CAN capture unavailable".into(),
        ))
    }
    /// False => the worker must NOT impose a fixed poll period: the
    /// loop runs as fast as transactions complete, so the adapter +
    /// ECU are the only rate governors (OpenPort: blocking ISO-TP
    /// transactions are already bus-paced). True (default) => the
    /// worker paces to `sample_interval_ms` (simulators, tests).
    fn paced(&self) -> bool {
        true
    }
}
