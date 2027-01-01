//! Subaru flash-only binaries from FastECU-kernels 686043e.
//! `BackupProfile::detect_kernel` picks the one that fits the connected ECU.
//! See kernels/PROVENANCE.md for licensing, source and example vehicle references.
use crate::ssm_can::denso_backup::BackupProfile;
use rt_core::{Error, Result};

#[derive(Debug)]
pub struct Kernel {
    pub label: &'static str,
    pub examples: &'static str,
    pub filename: &'static str,
    pub sha256: &'static str,
    pub profile: Option<BackupProfile>,
    bytes: &'static [u8],
}

impl Kernel {
    pub fn size(&self) -> usize {
        self.bytes.len()
    }

    pub(crate) fn verified(&self) -> Result<Vec<u8>> {
        if !rt_core::matches_sha256(self.bytes, self.sha256) {
            return Err(Error::Config(format!(
                "Invalid bundled kernel digest for {}",
                self.filename
            )));
        }
        Ok(self.bytes.to_vec())
    }
}

macro_rules! kernel {
    ($file:literal, $sha:literal, $label:literal, $examples:literal, $profile:expr) => {
        Kernel {
            filename: $file,
            sha256: $sha,
            label: $label,
            examples: $examples,
            profile: $profile,
            bytes: include_bytes!(concat!("../kernels/fastecu/", $file)),
        }
    };
}

pub static CATALOG: &[Kernel] = &[
    kernel!(
        "ssmk_can_tp_sh7058.bin",
        "65efd454c3b1919cea19615f5992983e97bb9cb28c76d42f397135308d2166fe",
        "SH7058 · ISO 15765",
        "2007 and later petrol models with an SH7058 and the subarucan flash method, such as Legacy, Liberty, Forester XT and Impreza WRX and STI.",
        Some(BackupProfile::BundledSh7058Read)
    ),
    kernel!(
        "ssmk_can_sh7058.bin",
        "e5cb755bbe0ce61f1aec5f889ac27febb49a08e6e171b57e297cd183bc28900e",
        "SH7058 / SH7058S · Raw CAN",
        "Denso CAN variants. Another transport than the ISO 15765 ECUs.",
        None
    ),
    kernel!(
        "ssmk_kline_sh7058.bin",
        "3143e8c6df82f32902a8f8720f207a1f942e2a086da6ad9192cf63df5c1553e4",
        "SH7058 · K-Line",
        "2005 and 2006 Impreza WRX and STI, Legacy GT, Forester XT and others with the sti05 flash method.",
        Some(BackupProfile::KLineSh7058)
    ),
    kernel!(
        "ssmk_can_sh7055.bin",
        "469a9c709db3e6db70368cf8d99cc3b05f0307385bebde0471ec9f21f0fe0360",
        "SH7055 · Raw CAN",
        "Denso CAN variants of the Forester, Impreza and Legacy.",
        None
    ),
    kernel!(
        "ssmk_kline_sh7055.bin",
        "057f8b02ed52c906a061db59f77133665f3987043098576ed26c29bc373034c2",
        "SH7055 · K-Line",
        "2004 Impreza WRX STI, Forester XT, Legacy and others with the sti04 flash method.",
        Some(BackupProfile::KLineSh7055)
    ),
    kernel!(
        "ssmk_can_tp_sh7058d_euro4.bin",
        "b8db197fcf1b47147954c2f31c1114a4476e1f5ec4817f639377b6c6795efdb9",
        "SH7058D Euro 4 · ISO 15765",
        "2007 Legacy 2.0 turbo diesel.",
        None
    ),
    kernel!(
        "ssmk_can_tp_sh7059d_euro5.bin",
        "77148c8611b07924ce3f150b3ab7670cd64ece2cc972b88bd022b24e51a7a5d4",
        "SH7059D Euro 5 · ISO 15765",
        "2011 Forester 2.0 turbo diesel.",
        None
    ),
    kernel!(
        "ssmk_can_sh7059d_euro5.bin",
        "3dc3b68a502b499aa80aa257ec4ec1b3ade250842e6e0c001dcd49209da5d4fe",
        "SH7059D Euro 5 · Raw CAN",
        "Denso CAN diesel variants. Check transport separately from model year.",
        None
    ),
];

pub fn for_profile(profile: BackupProfile) -> Option<&'static Kernel> {
    CATALOG.iter().find(|k| k.profile == Some(profile))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_images_are_distinct_and_each_profile_has_its_own() {
        let mut seen = std::collections::HashSet::new();
        for kernel in CATALOG {
            assert!(seen.insert(kernel.sha256));
            assert_eq!(kernel.verified().unwrap().len(), kernel.size());
            if let Some(profile) = kernel.profile {
                assert_eq!(kernel.filename, profile.kernel_file());
                assert_eq!(profile.kernel().unwrap(), kernel.bytes);
                let can = profile == BackupProfile::BundledSh7058Read;
                assert_eq!(profile.spec().writable, !can);
                let target = Some(BackupProfile::NAME_SH7058);
                assert_eq!(profile.matches_target(target), can);
                assert!(!profile.matches_target(None));
                assert!(!profile.matches_target(Some("other")));
            }
        }
        assert_eq!(seen.len(), 8);
        assert_eq!(CATALOG.iter().filter(|k| k.profile.is_some()).count(), 3);
        assert!(for_profile(BackupProfile::Sh7058DensoCan1MiB).is_none());
    }
}
