//! Simulator protocol, not an OEM diagnostic service or a real flash layout.

use std::sync::OnceLock;
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
pub enum FlashProfile {
    MockDenso1MiB,
}

impl FlashProfile {
    pub const NAME: &'static str = "mock-denso-1m-v1";
    pub const ECU_ID: &'static str = "52125A5007";
    pub const SIZE: usize = 1_048_576;
    pub const SHA256: &'static str =
        "205443e35c2976287f07eba548f32db9ce498e4a55d54f0152c115e5e5478025";
}

pub const BACKUP_BUDGET: Duration = Duration::from_secs(5);
pub(crate) const READ_PAGE: u8 = 0xee;
pub(crate) const PAGE_REPLY: u8 = 0xef;
pub(crate) const PAGE_BYTES: usize = 512;
pub(crate) const PAGE_COUNT: u32 = (FlashProfile::SIZE / PAGE_BYTES) as u32;

/// The simulator owns one immutable, synthetic image. No address or data
/// is mapped to the simulator's normal SSM memory space.
pub(crate) fn reply(ecu_id: &str, body: &[u8]) -> Option<Vec<u8>> {
    let page = u32::from_be_bytes(body.try_into().ok()?);
    if !ecu_id.eq_ignore_ascii_case(FlashProfile::ECU_ID) || page >= PAGE_COUNT {
        return None;
    }
    static IMAGE: OnceLock<Vec<u8>> = OnceLock::new();
    let image = IMAGE.get_or_init(|| {
        (0..FlashProfile::SIZE)
            .map(|i| ((i * 73) ^ (i >> 8) ^ (i >> 16) ^ 0xa7) as u8)
            .collect()
    });
    let start = page as usize * PAGE_BYTES;
    let mut response = Vec::with_capacity(1 + 4 + PAGE_BYTES);
    response.push(PAGE_REPLY);
    response.extend_from_slice(body);
    response.extend_from_slice(&image[start..start + PAGE_BYTES]);
    Some(response)
}
