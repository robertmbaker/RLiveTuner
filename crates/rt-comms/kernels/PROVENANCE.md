# Subaru ECU flash kernels

## Bundled builds

The eight unmodified Subaru engine flash images in `fastecu/` come from
[FastECU-kernels revision 686043e](https://github.com/miikasyvanen/FastECU-kernels/tree/686043e2b11ef0d9097dbdc3ad96231dc07fff5b)
by Miika Syvänen and contributors, based on nisprog. Copyright (c) fenugrec
2016-2022, a33b 2020. Distributed under the GNU GPL v3 without warranty.
See [GPL v3](../../../LICENSES/GPL-3.0.txt) and the individual source notices.

[Corresponding source](fastecu/source.zip) contains the unmodified SH source,
headers, linker scripts, Makefile, compile.sh, BUILDING.md, COPYING.txt and
support files from that revision. Extract it and follow BUILDING.md with
the GNU SH toolchain. Use the FLASH engine targets listed in compile.sh.
The archive omits upstream binary outputs, CI metadata and the unrelated
MC68HC16Y5 tree. Distribute this source and the notices with the images,
including when embedded in the desktop executable. See [SHA256SUMS](fastecu/SHA256SUMS)
for the individual pins.

The catalog covers SH7055 and SH7058 K-Line and raw CAN, SH7058 ISO 15765,
SH7058D Euro 4 ISO 15765 and SH7059D Euro 5 raw CAN and ISO 15765.
[FastECU protocol examples](https://github.com/miikasyvanen/FastECU/blob/61df62108bf855cf375473b5bc7b2001449a7ff6/config/protocols.cfg)
are identification hints only. No bundled build has been verified on hardware
here. `rt_core::flash_method` decides which ECUs a kernel is for, and
`BackupProfile::detect_kernel` picks it. Three images are in use:

- `ssmk_can_tp_sh7058.bin` (4,692 bytes) for reads only. It shares its filename
  and identification text with the external build below. Neither is sufficient
  to prove build identity.
- `ssmk_kline_sh7058.bin` and `ssmk_kline_sh7055.bin` for reads and writes over
  K-Line, tested with a simulated ECU only.

## External build, tested on hardware (excluded from distribution)

We could not establish the exact source revision for the tested image.
Set `RLIVETUNER_KERNEL` to a lawfully obtained copy of `ssmk_can_tp_sh7058.bin`.
When unset, the app checks the FastECU installation path below. An invalid
override disables writes even if a matching installed copy exists.
RLiveTuner verifies its size and SHA-256 before uploading.

- Size: 6428 bytes
- SHA-256: `5fb9cb8973c6a3746e0e6a3afa328e9db57c66dd8d227ab3872cd2f80946b82e`
- Source: byte-identical copy from this machine's FastECU install
  (`%LOCALAPPDATA%/FastECU/0.1.0-beta.5/kernels/ssmk_can_tp_sh7058.bin`;
  FastECU = github.com/miikasyvanen/FastECU kernel bundle).
- Bench evidence: this is the kernel FastECU loaded on the A2TB000N
  bench ECU (identify 52125A5007) on 2026-12-02 16:51 under flashmethod
  `sub_ecu_denso_sh7058_can`; it answered `request_kernel_id` ~50 ms
  after the start routine ("FastECU Subaru SH7058 iso15765 Kernel
  v1.00") and the full 1 MiB read completed to `calibrations/read.bin`.
- Loaded into ECU RAM at 0xFFFF3000 (encrypted + checksummed by the
  upload path), executed only while the ECU is in kernel mode.
  RLiveTuner uses this external kernel for both backup and write operations.

## Historical raw CAN bench observations (external build)

- Raw-framing kernel for the older `sub_ecu_denso_sh7058_densocan`
  method — it does not speak ISO-TP, so an ISO-TP-framed tester starts
  it successfully and then hears nothing. Bench 2026-12-02: three dead
  launches (entry, upload, `71` start all OK, kernel then silent).
  FastECU's own densocan attempt on this ECU failed too
  (2026-11-23 23:28, at the 29-bit bootmode link).
- Local install copy hashes
  `882a32d0e1cb5d4f2ba5708fa330545aa05f1b0e351ed58ffeef43a40f276220`
  (the GitHub-bundle copy fetched earlier hashes
  `e5cb755bbe0ce61f1aec5f889ac27febb49a08e6e171b57e297cd183bc28900e` —
  the bundle has at least two revisions; another reason to pin to the
  exact bytes the bench already accepted).
