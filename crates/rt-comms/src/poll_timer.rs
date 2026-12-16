//! Windows timer resolution for the OpenPort serial polling loop.

#[link(name = "winmm")]
unsafe extern "system" {
    fn timeBeginPeriod(period: u32) -> u32;
    fn timeEndPeriod(period: u32) -> u32;
}

const PERIOD_MS: u32 = 1;

pub(crate) struct PollTimer {
    acquired: bool,
}

impl PollTimer {
    pub(crate) fn request() -> Self {
        // SAFETY: a 1 ms request takes no pointers; a successful call is
        // paired with timeEndPeriod by Drop.
        let result = unsafe { timeBeginPeriod(PERIOD_MS) };
        if result != 0 {
            log::warn!(
                "OpenPort: could not request a 1 ms Windows timer ({result}); using the default"
            );
        }
        Self {
            acquired: result == 0,
        }
    }
}

impl Drop for PollTimer {
    fn drop(&mut self) {
        if self.acquired {
            // SAFETY: balances our successful request with the same period.
            unsafe { timeEndPeriod(PERIOD_MS) };
        }
    }
}
