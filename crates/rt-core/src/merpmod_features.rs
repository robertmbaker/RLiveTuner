//! Finds out which MerpMod features the ROM in a connected ECU has.
//!
//! The linker moves MerpMod's code with every change. Only the places in the
//! stock ROM that a patch redirects stay the same, and patch files name them
//! ([`RomHooks`]). From there this follows the code as the ECU runs it. The
//! patch file only tells where to look, never what is installed.

use std::collections::HashMap;

use crate::patch_catalog::Evidence;
use crate::rom_hooks::RomHooks;

pub type Finding = (Evidence, &'static str);
/// An early answer is an `Err`, so that `?` can give it.
type Outcome<T = Finding> = Result<T, Finding>;

const RESET: &str = "Memory Reset Subroutine Hook";
const RESET_LIMIT: &str = "Memory Reset Limit Hook";
const AIRFLOW: &str = "Speed Density Maf Subroutine Hook";
const REV_LIMIT: &str = "Rev Limit Subroutine Hook";
const INJECTORS: &str = "Injector Scalar Hook";
const TIP_IN: &str = "Tip In Enrichment Pull2D Hook";
/// One of these runs MerpMod's main routine.
const MAIN: [&str; 4] = [
    "Main Subroutine Hook WGDC",
    "Main Subroutine Hook POLF",
    "WGDC Subroutine Hook",
    "POLF Subroutine Hook",
];

pub const NO_PATCH_FILE: Finding = (
    Evidence::Unknown,
    "No patch file for this ROM was used on this PC. Choose its .patch file once in Patching, then reconnect",
);
const NO_HOOK: Finding = (
    Evidence::Unknown,
    "The patch files used on this PC do not have this feature",
);
const UNREADABLE: Finding = (Evidence::Unknown, "Incomplete ECU read; reconnect to retry");
const UNRECOGNIZED: Finding = (
    Evidence::Unknown,
    "The code is changed in a way that was not recognized",
);

const fn stock(why: &'static str) -> Finding {
    (Evidence::NotDetected, why)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Features {
    pub flex_fuel: Finding,
    pub si_drive_maps: Finding,
    pub speed_density: Finding,
    pub ram_persist: Finding,
}

impl Features {
    /// `fetch` reads bytes from the ECU, up to [`BLOCK`] at a time.
    pub fn detect(hooks: &RomHooks, fetch: impl FnMut(&[u32]) -> Option<Vec<u8>>) -> Self {
        let mut rom = Rom {
            hooks,
            fetch,
            blocks: HashMap::new(),
        };
        let one = |outcome: Outcome| outcome.unwrap_or_else(|early| early);
        // The reads have a time limit. Tuning needs the last two most.
        let ram_persist = one(rom.ram_persist());
        let speed_density = one(rom.speed_density());
        let flex_fuel = one(rom.flex_fuel());
        let si_drive_maps = one(rom.si_drive_maps());
        Self {
            flex_fuel,
            si_drive_maps,
            speed_density,
            ram_persist,
        }
    }

    pub const fn all(finding: Finding) -> Self {
        Self {
            flex_fuel: finding,
            si_drive_maps: finding,
            speed_density: finding,
            ram_persist: finding,
        }
    }
}

/// Bytes in one read. They always belong to one aligned block.
pub const BLOCK: usize = 32;
/// More than any real ROM needs.
const MAX_BLOCKS: usize = 120;
/// More than MerpMod's variables take.
const VARIABLES: u32 = 0x1000;

/// ROM content, read when it is needed.
struct Rom<'a, F> {
    hooks: &'a RomHooks,
    fetch: F,
    blocks: HashMap<u32, Option<[u8; BLOCK]>>,
}

/// What a routine does, as far as it was followed.
#[derive(Default)]
struct Routine {
    /// Where the calls go, if that is known.
    calls: Vec<Option<u32>>,
    /// Constants that are loaded.
    constants: Vec<u32>,
    /// RAM addresses of which one byte is read.
    bytes: Vec<u32>,
    compares: usize,
    /// The first call depends on a comparison.
    conditional: bool,
    /// The routine ends by continuing at another one.
    jump: Option<u32>,
}

/// Room for patched code. The vector table is below.
fn is_code(address: u32) -> bool {
    (0x400..0x20_0000).contains(&address) && address.is_multiple_of(2)
}

fn is_ram(address: u32) -> bool {
    (0xFFFF_0000..0xFFFF_E000).contains(&address)
}

/// `value` belongs to the variables that start at `base`.
fn is_variable(value: u32, base: u32) -> bool {
    is_ram(base) && (base..base + VARIABLES).contains(&value)
}

impl Routine {
    fn ram(&self) -> impl Iterator<Item = u32> {
        self.constants.iter().copied().filter(|c| is_ram(*c))
    }
}

impl<F: FnMut(&[u32]) -> Option<Vec<u8>>> Rom<'_, F> {
    fn byte(&mut self, address: u32) -> Outcome<u8> {
        let start = address & !(BLOCK as u32 - 1);
        if !self.blocks.contains_key(&start) {
            if self.blocks.len() >= MAX_BLOCKS || address >= 0x20_0000 {
                return Err(UNRECOGNIZED);
            }
            let addresses: [u32; BLOCK] = std::array::from_fn(|i| start + i as u32);
            let bytes = (self.fetch)(&addresses).and_then(|b| b.try_into().ok());
            // A failed read is not repeated for the next feature.
            self.blocks.insert(start, bytes);
        }
        let block = self.blocks[&start].ok_or(UNREADABLE)?;
        Ok(block[(address - start) as usize])
    }

    fn half(&mut self, address: u32) -> Outcome<u16> {
        Ok(u16::from_be_bytes([
            self.byte(address)?,
            self.byte(address + 1)?,
        ]))
    }

    fn word(&mut self, address: u32) -> Outcome<u32> {
        let high = u32::from(self.half(address)?);
        Ok(high << 16 | u32::from(self.half(address + 2)?))
    }

    /// The value at a hook now, and in the stock ROM.
    fn hook(&mut self, name: &str) -> Outcome<(u32, u32)> {
        let hook = self.hooks.hooks.get(name).ok_or(NO_HOOK)?;
        Ok((self.word(hook.address)?, hook.stock))
    }

    /// Read SH-2 code from its start until `done`, or until it ends.
    fn routine(&mut self, entry: u32, done: impl Fn(&Routine) -> bool) -> Outcome<Routine> {
        let mut out = Routine::default();
        if !is_code(entry) {
            return Err(UNRECOGNIZED);
        }
        let mut registers = [None; 16];
        for at in (entry..entry + 0x200).step_by(2) {
            let op = self.half(at)?;
            let n = usize::from(op >> 8 & 15);
            let m = usize::from(op >> 4 & 15);
            match op {
                // mov.l @(disp,PC),Rn
                0xD000..=0xDFFF => {
                    let value = self.word((at & !3) + 4 + u32::from(op & 0xFF) * 4)?;
                    out.constants.push(value);
                    registers[n] = Some(value);
                }
                // mov.b @Rm,Rn
                _ if op & 0xF00F == 0x6000 => {
                    out.bytes.extend(registers[m].filter(|a| is_ram(*a)));
                    registers[n] = None;
                }
                // mov.l @Rm,Rn: only a constant when it is in ROM
                _ if op & 0xF00F == 0x6002 => {
                    registers[n] = match registers[m] {
                        Some(a) if is_code(a) && a % 4 == 0 => Some(self.word(a)?),
                        _ => None,
                    };
                }
                // jsr @Rn
                _ if op & 0xF0FF == 0x400B => {
                    out.calls.push(registers[n]);
                    registers[..8].fill(None);
                }
                // jmp @Rn
                _ if op & 0xF0FF == 0x402B => {
                    out.jump = registers[n];
                    return Ok(out);
                }
                // rts
                0x000B => return Ok(out),
                // cmp/eq Rm,Rn
                _ if op & 0xF00F == 0x3000 => out.compares += 1,
                // bt, bf, bt/s, bf/s
                0x8900..=0x89FF | 0x8B00..=0x8BFF | 0x8D00..=0x8DFF | 0x8F00..=0x8FFF => {
                    out.conditional |= out.compares > 0 && out.calls.is_empty();
                }
                // Stores, floating point and nop change no register that matters.
                0x0009 | 0x2000..=0x2FFF | 0xF000..=0xFFFF => {}
                _ => registers[n] = None,
            }
            if done(&out) {
                break;
            }
        }
        Ok(out)
    }

    fn ram_persist(&mut self) -> Outcome {
        let (reset, stock_reset) = self.hook(RESET)?;
        let limit = match self.hook(RESET_LIMIT) {
            Err(NO_HOOK) => None,
            limit => Some(limit?),
        };
        let stock_limit = limit.is_none_or(|(now, stock)| now == stock);
        if reset == stock_reset && stock_limit {
            return Ok(stock(
                "Stock RAM reset: the ECU clears all RAM when power was lost",
            ));
        }
        // Other patches may run first and then continue with MerpMod's part.
        let mut entry = reset;
        let mut start = Routine::default();
        for _ in 0..3 {
            start = self.routine(entry, |r| r.calls.len() == 2)?;
            match start.jump {
                Some(next) if start.calls.is_empty() => entry = next,
                _ => break,
            }
        }
        // MerpMod calls the stock reset first, then sets up its own RAM.
        let [Some(first), Some(setup)] = start.calls[..] else {
            return Ok(UNRECOGNIZED);
        };
        if first != stock_reset {
            return Ok(UNRECOGNIZED);
        }
        // The setup must only clear that RAM when the ECU ID in it is not the
        // one in the ROM.
        let setup = self.routine(setup, |r| !r.calls.is_empty())?;
        let (limit, old_limit) = match limit {
            Some(limit) if !stock_limit => limit,
            // This build keeps its RAM, but the patch files do not say where
            // the limit is.
            None if setup.conditional => return Err(NO_HOOK),
            _ => {
                return Ok(stock(
                    "MerpMod is installed, but the stock reset still clears its RAM",
                ));
            }
        };
        if !(is_ram(limit) && limit < old_limit)
            || !setup.conditional
            || !setup.constants.contains(&self.hooks.ecu_id)
            || !matches!(setup.calls[..], [Some(clear)] if is_code(clear))
        {
            return Ok(UNRECOGNIZED);
        }
        // The address of MerpMod's variables, which start with that ECU ID.
        Ok(match setup.ram().next() {
            Some(variables) if variables > limit => (
                Evidence::Verified,
                "The reset leaves MerpMod's RAM alone, and MerpMod clears it only for another ECU ID",
            ),
            Some(_) => stock(
                "The reset clears part of MerpMod's RAM: its limit does not fit this build. Rebuild all files",
            ),
            None => UNRECOGNIZED,
        })
    }

    fn speed_density(&mut self) -> Outcome {
        let (airflow, lookup) = self.hook(AIRFLOW)?;
        if airflow == lookup {
            return Ok(stock("Stock airflow calculation from the MAF sensor"));
        }
        // It still looks up the sensor's airflow. Then it takes manifold
        // pressure and engine speed from RAM to look up the efficiency.
        let sensor = |r: &Routine| r.calls.iter().position(|c| *c == Some(lookup));
        let code = self.routine(airflow, |r| {
            sensor(r).is_some_and(|i| r.calls.len() > i + 1) || r.calls.len() > 8
        })?;
        let mut ram: Vec<_> = code.ram().collect();
        ram.sort_unstable();
        ram.dedup();
        Ok(if sensor(&code).is_some() && ram.len() >= 3 {
            (
                Evidence::Verified,
                "The airflow calculation runs MerpMod's speed density code, which also reads the MAF sensor",
            )
        } else {
            UNRECOGNIZED
        })
    }

    /// The routine that reads the ethanol and map switch inputs.
    fn input_handler(&mut self) -> Outcome<u32> {
        const NONE: Finding = stock("This ROM has no ethanol or map switch input");
        let (limiter, old) = self.hook(REV_LIMIT)?;
        if limiter == old {
            // Without the rev limiter, the main routine can still read them.
            for name in MAIN {
                match self.hook(name) {
                    Err(NO_HOOK) => {}
                    main if main?.0 == main?.1 => {}
                    _ => return Err(UNRECOGNIZED),
                }
            }
            return Err(NONE);
        }
        let code = self.routine(limiter, |r| r.calls.len() == 3)?;
        // It ends with what is left of the stock rev limiter.
        let is_rest = |c: &Option<u32>| c.is_some_and(|c| (old..old + 0x400).contains(&c));
        match &code.calls[..] {
            [Some(_), Some(input), rest] if is_rest(rest) => Ok(*input),
            [Some(_), rest] if is_rest(rest) => Err(NONE),
            _ => Err(UNRECOGNIZED),
        }
    }

    fn flex_fuel(&mut self) -> Outcome {
        let (scaling, old_scaling) = self.hook(INJECTORS)?;
        let (tip_in, lookup) = self.hook(TIP_IN)?;
        if scaling == old_scaling && tip_in == lookup {
            return Ok(stock("Stock injector scaling and tip-in enrichment"));
        }
        if scaling == old_scaling || tip_in == lookup {
            return Ok(UNRECOGNIZED);
        }
        // The stock enrichment, times one that depends on the ethanol blend.
        // The blend is in the same RAM as the new injector scaling.
        let code = self.routine(tip_in, |r| r.calls.len() == 2)?;
        let blend = code.ram().any(|base| is_variable(scaling, base));
        let [Some(first), Some(second)] = code.calls[..] else {
            return Ok(UNRECOGNIZED);
        };
        if first != lookup || !is_code(second) || !blend {
            return Ok(UNRECOGNIZED);
        }
        self.input_handler()?;
        Ok((
            Evidence::Verified,
            "Injector scaling and tip-in enrichment follow MerpMod's ethanol blend, and its input is read",
        ))
    }

    fn si_drive_maps(&mut self) -> Outcome {
        let input = self.input_handler()?;
        if !is_code(input) {
            return Ok(UNRECOGNIZED);
        }
        let mut checked = Vec::new();
        let mut before = 0;
        for at in (input..input + 0x600).step_by(2) {
            let op = self.half(at)?;
            // mov.l @(disp,PC),Rn and jsr @Rn
            if op & 0xF0FF == 0x400B && before & 0xFF00 == 0xD000 | op & 0x0F00 {
                let from = ((at - 2) & !3) + 4 + u32::from(before & 0xFF) * 4;
                let target = self.word(from)?;
                if is_code(target) && !checked.contains(&target) {
                    checked.push(target);
                    if self.is_selector(target)? {
                        return Ok((
                            Evidence::Verified,
                            "MerpMod selects the maps from the SI-Drive switch position",
                        ));
                    }
                }
            }
            // The end: rts after a register is restored
            if op == 0x000B && before & 0xF00F == 0x6006 {
                return Ok(if checked.is_empty() {
                    UNRECOGNIZED
                } else {
                    stock("MerpMod's map switching has no SI-Drive input in this ROM")
                });
            }
            before = op;
        }
        Ok(UNRECOGNIZED)
    }

    /// Whether this only turns one byte of the ECU into a map number: it
    /// compares it with three positions and keeps the result in MerpMod's RAM.
    fn is_selector(&mut self, entry: u32) -> Outcome<bool> {
        let code = self.routine(entry, |r| !r.calls.is_empty())?;
        let (Some(switch), Some(first)) = (code.bytes.first(), code.constants.first()) else {
            return Ok(false);
        };
        let own = code.constants.iter().any(|base| {
            is_ram(*base) && !is_variable(*switch, *base) && !is_variable(*base, *switch)
        });
        Ok(code.calls.is_empty() && switch == first && code.compares >= 3 && own)
    }
}

#[cfg(test)]
mod tests;
