//! Tactrix OpenPort 2.0 standalone SD-card `logcfg.txt` generator.
//!
//! Converts selected RomRaider logger definition parameters (protocol `P*`,
//! per-ECU `E*`, switches `S*`, and calculated `<depends>` parameters) into a
//! ready-to-drop `logcfg.txt` for an OpenPort 2.0 microSD card, modeled after
//! `hunterjm/openport-logcfg` and Tactrix's official OpenPort 2.0 standalone
//! logging specification.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::Result;
use crate::loggerdef::{LoggerConversion, LoggerDef, LoggerParam};
use crate::maps::parse_tree;

/// OpenPort 2.0 firmware supports up to 60 parameters per `logcfg.txt`.
pub const OP2_MAX_PARAMS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogCfgProtocol {
    /// SSM over CAN (`type = ssmcan`) — 2008+ CAN Subarus, faster logging.
    SsmCan,
    /// SSM over K-Line (`type = ssmk`) — older Subarus / fallback.
    SsmK,
}

impl LogCfgProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            LogCfgProtocol::SsmCan => "ssmcan",
            LogCfgProtocol::SsmK => "ssmk",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogCfgTrigger {
    /// Start logging when Rear Defogger Switch is ON (`0x64` bit 5 == 1).
    Defogger,
    /// Start logging when Engine Speed > 0 RPM, stop when RPM == 0.
    EngineRunning,
    /// Log continuously whenever the OpenPort 2.0 is powered on the car.
    AlwaysOn,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogCfgParamSelection {
    /// RomRaider parameter or switch ID (e.g. `"P8"`, `"E2"`, `"S20"`).
    pub id: String,
    /// Selected conversion units (None = first/default conversion).
    pub units: Option<String>,
    /// Optional OpenPort 2.0 `sampgroup` (0 = every cycle, 1..=15 = shared slot).
    pub sampgroup: u8,
}

#[derive(Debug, Clone)]
pub struct LogCfgOptions {
    pub ecu_id: String,
    pub protocol: LogCfgProtocol,
    pub trigger: LogCfgTrigger,
    pub zero_sample_count: bool,
    pub zero_time_count: bool,
    pub debug_noout: bool,
    pub selected: Vec<LogCfgParamSelection>,
}

impl Default for LogCfgOptions {
    fn default() -> Self {
        Self {
            ecu_id: String::new(),
            protocol: LogCfgProtocol::SsmCan,
            trigger: LogCfgTrigger::Defogger,
            zero_sample_count: true,
            zero_time_count: true,
            debug_noout: false,
            selected: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogCfgOutput {
    pub text: String,
    pub param_count: usize,
    pub warnings: Vec<String>,
}

/// Format a parameter name + units for OpenPort 2.0 `paramname`:
/// spaces become `_`, commas stripped, units appended in `(...)` if non-empty.
pub fn format_op2_param_name(name: &str, units: &str) -> String {
    let clean_name = name.trim().replace(' ', "_").replace(',', "");
    let clean_units = units.trim().replace(' ', "_").replace(',', "");
    if clean_units.is_empty() {
        clean_name
    } else {
        format!("{clean_name}({clean_units})")
    }
}

/// Parse a RomRaider Logger `profile.xml` and return all `<parameter livedata="selected">`
/// (and selected `<switch>`) entries.
pub fn parse_romraider_profile_xml(xml: &[u8]) -> Result<Vec<LogCfgParamSelection>> {
    let root = parse_tree(xml)?;
    let mut out = Vec::new();
    fn walk(n: &crate::maps::Node, out: &mut Vec<LogCfgParamSelection>) {
        if (n.name == "parameter" || n.name == "switch")
            && n.attr("livedata")
                .is_some_and(|v| v.eq_ignore_ascii_case("selected"))
        {
            if let Some(id) = n.attr("id") {
                let units = n
                    .attr("units")
                    .map(|s| s.to_string())
                    .filter(|s| !s.is_empty());
                out.push(LogCfgParamSelection {
                    id: id.trim().to_string(),
                    units,
                    sampgroup: 0,
                });
            }
        }
        for c in &n.children {
            walk(c, out);
        }
    }
    walk(&root, &mut out);
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Atom(String),
    Op(char),
    LParen,
    RParen,
}

fn tokenize_expr(expr: &str) -> Vec<Tok> {
    let mut toks = Vec::new();
    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        if c == '(' {
            toks.push(Tok::LParen);
            i += 1;
            continue;
        }
        if c == ')' {
            toks.push(Tok::RParen);
            i += 1;
            continue;
        }
        if matches!(c, '+' | '-' | '*' | '/' | '^') {
            // Unary minus: at start, after '(', or after another operator -> emit 0 - <next>
            let unary =
                c == '-' && matches!(toks.last(), None | Some(Tok::LParen) | Some(Tok::Op(_)));
            if unary {
                // If followed immediately by a number literal, fold into a negative literal
                if i + 1 < chars.len() && (chars[i + 1].is_ascii_digit() || chars[i + 1] == '.') {
                    let start = i;
                    i += 1;
                    while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                        i += 1;
                    }
                    toks.push(Tok::Atom(chars[start..i].iter().collect()));
                    continue;
                }
                toks.push(Tok::Atom("0".into()));
            }
            toks.push(Tok::Op(c));
            i += 1;
            continue;
        }
        // Bracketed dependency reference like `[P8:rpm]`
        if c == '[' {
            let start = i;
            i += 1;
            while i < chars.len() && chars[i] != ']' {
                i += 1;
            }
            if i < chars.len() {
                i += 1;
            }
            toks.push(Tok::Atom(chars[start..i].iter().collect()));
            continue;
        }
        // Number or identifier token
        let start = i;
        while i < chars.len()
            && !chars[i].is_whitespace()
            && !matches!(chars[i], '+' | '-' | '*' | '/' | '^' | '(' | ')' | '[')
        {
            i += 1;
        }
        toks.push(Tok::Atom(chars[start..i].iter().collect()));
    }
    toks
}

fn prec(op: char) -> u8 {
    match op {
        '^' => 3,
        '*' | '/' => 2,
        '+' | '-' => 1,
        _ => 0,
    }
}

/// Convert an infix RomRaider conversion expression (e.g. `(x-40)*9/5+32` or
/// `x*.01933677`) into comma-separated OpenPort 2.0 RPN (`x,40,-,9,*,5,/,32,+`).
pub fn infix_to_rpn(expr: &str) -> String {
    let toks = tokenize_expr(expr);
    let mut out: Vec<String> = Vec::new();
    let mut ops: Vec<Tok> = Vec::new();
    for tok in toks {
        match tok {
            Tok::Atom(a) => out.push(a),
            Tok::LParen => ops.push(Tok::LParen),
            Tok::RParen => {
                while let Some(top) = ops.pop() {
                    match top {
                        Tok::LParen => break,
                        Tok::Op(op) => out.push(op.to_string()),
                        _ => {}
                    }
                }
            }
            Tok::Op(op) => {
                let right_assoc = op == '^';
                while let Some(&Tok::Op(top)) = ops.last() {
                    if (!right_assoc && prec(op) <= prec(top))
                        || (right_assoc && prec(op) < prec(top))
                    {
                        ops.pop();
                        out.push(top.to_string());
                    } else {
                        break;
                    }
                }
                ops.push(Tok::Op(op));
            }
        }
    }
    while let Some(top) = ops.pop() {
        if let Tok::Op(op) = top {
            out.push(op.to_string());
        }
    }
    out.join(",")
}

/// Natural sort key for RomRaider parameter IDs (`P*` first, then `E*`, then `S*`,
/// sorted numerically within each prefix).
fn param_id_sort_key(id: &str) -> (u8, u32, String) {
    let prefix = match id.chars().next() {
        Some('P') | Some('p') => 0,
        Some('E') | Some('e') => 1,
        Some('S') | Some('s') => 2,
        _ => 3,
    };
    let num: u32 = id.get(1..).and_then(|s| s.parse().ok()).unwrap_or(u32::MAX);
    (prefix, num, id.to_string())
}

fn pick_conversion<'a>(
    p: &'a LoggerParam,
    want_units: Option<&str>,
) -> Option<&'a LoggerConversion> {
    if let Some(u) = want_units {
        if let Some(c) = p
            .conversions
            .iter()
            .find(|c| c.units.eq_ignore_ascii_case(u))
        {
            return Some(c);
        }
    }
    p.conversions.first()
}

fn extract_ref_units(expr: &str, ref_id: &str) -> Option<String> {
    let needle = format!("[{ref_id}:");
    let start = expr.find(&needle)? + needle.len();
    let end = expr[start..].find(']')?;
    let u = expr[start..start + end].trim();
    if u.is_empty() {
        None
    } else {
        Some(u.to_string())
    }
}

fn replace_ref_in_rpn(rpn: &str, ref_id: &str, replacement: &str) -> String {
    let bracket_prefix = format!("[{ref_id}:");
    let bracket_exact = format!("[{ref_id}]");
    rpn.split(',')
        .map(|tok| {
            if tok == ref_id
                || tok == bracket_exact
                || (tok.starts_with(&bracket_prefix) && tok.ends_with(']'))
            {
                replacement
            } else {
                tok
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

#[derive(Debug, Clone)]
struct EmittedParam {
    comment: String,
    paramname: String,
    paramid: Option<u32>,
    databits: Option<u8>,
    offsetbits: Option<u8>,
    isfloat: bool,
    scalingrpn: Option<String>,
    sampgroup: u8,
    is_visible: bool,
}

impl EmittedParam {
    fn write_to(&self, out: &mut String) {
        out.push_str(&format!("; {}\n", self.comment));
        out.push_str(&format!("paramname = {}\n", self.paramname));
        if let Some(id) = self.paramid {
            out.push_str(&format!("paramid = 0x{id:X}\n"));
        }
        if self.isfloat {
            out.push_str("isfloat = 1\n");
        } else if let Some(bits) = self.databits {
            if bits != 8 {
                out.push_str(&format!("databits = {bits}\n"));
            }
        }
        if let Some(off) = self.offsetbits {
            out.push_str(&format!("offsetbits = {off}\n"));
        }
        if let Some(ref rpn) = self.scalingrpn {
            if !rpn.is_empty() && rpn != "x" {
                out.push_str(&format!("scalingrpn = {rpn}\n"));
            }
        }
        if self.sampgroup > 0 {
            out.push_str(&format!("sampgroup = {}\n", self.sampgroup));
        }
        if !self.is_visible {
            out.push_str("isvisible = 0\n");
        }
        out.push('\n');
    }
}

/// Generate an OpenPort 2.0 standalone `logcfg.txt` from a `LoggerDef` and options.
pub fn generate_logcfg(def: &LoggerDef, opts: &LogCfgOptions) -> LogCfgOutput {
    let ecu_lower = opts.ecu_id.trim().to_ascii_lowercase();
    let param_by_id: HashMap<&str, &LoggerParam> =
        def.params.iter().map(|p| (p.id.as_str(), p)).collect();
    let switch_by_id: HashMap<&str, &crate::loggerdef::LoggerSwitch> =
        def.switches.iter().map(|s| (s.id.as_str(), s)).collect();

    // Sort selected IDs naturally (P* before E* before S*)
    let mut selected = opts.selected.clone();
    selected.sort_by(|a, b| param_id_sort_key(&a.id).cmp(&param_id_sort_key(&b.id)));
    selected.dedup_by(|a, b| a.id == b.id);

    let mut warnings = Vec::new();
    let mut logged: Vec<EmittedParam> = Vec::new();
    let mut hidden: BTreeMap<String, EmittedParam> = BTreeMap::new();
    let mut calculated: Vec<EmittedParam> = Vec::new();

    // Track (id, units) -> paramname for already-selected visible params so
    // calculated params can reuse them instead of duplicating them as hidden.
    let mut visible_names: HashMap<String, (String, String)> = HashMap::new();
    let mut used_paramnames: HashSet<String> = HashSet::new();

    let mut unique_name = |base: String| -> String {
        if used_paramnames.insert(base.clone()) {
            return base;
        }
        for i in 2..=99 {
            let cand = format!("{base}_{i}");
            if used_paramnames.insert(cand.clone()) {
                return cand;
            }
        }
        base
    };

    // Pass 1: emit non-calculated params and switches
    for sel in &selected {
        if let Some(sw) = switch_by_id.get(sel.id.as_str()) {
            let pname = unique_name(format_op2_param_name(&sw.name, ""));
            logged.push(EmittedParam {
                comment: format!("{} - {}", sw.id, sw.name),
                paramname: pname,
                paramid: Some(sw.byte_addr),
                databits: Some(1),
                offsetbits: Some(sw.bit),
                isfloat: false,
                scalingrpn: None,
                sampgroup: sel.sampgroup.min(15),
                is_visible: true,
            });
            continue;
        }
        let Some(p) = param_by_id.get(sel.id.as_str()) else {
            warnings.push(format!("unknown parameter ID {}", sel.id));
            continue;
        };
        if p.depends {
            continue; // handled in Pass 2
        }
        let conv = pick_conversion(p, sel.units.as_deref());
        let units = conv.map(|c| c.units.as_str()).unwrap_or(p.unit.as_str());
        let expr = conv
            .map(|c| c.expr.as_str())
            .filter(|e| !e.is_empty())
            .or(p.expr.as_deref());
        let storagetype = conv.map(|c| c.storagetype.as_str()).unwrap_or("");

        let (addr, len, is_ecu) = if p.ecu_addresses.is_empty() {
            (p.address, p.len, false)
        } else {
            match p
                .ecu_addresses
                .iter()
                .find(|b| b.ecu_ids.iter().any(|i| i == &ecu_lower))
            {
                Some(b) => (b.address, b.len, true),
                None => {
                    warnings.push(format!(
                        "{} ({}) has no address for ECU '{}'",
                        p.id, p.name, opts.ecu_id
                    ));
                    continue;
                }
            }
        };

        let isfloat = storagetype.eq_ignore_ascii_case("float") || (is_ecu && len == 4);
        let databits = if isfloat {
            None
        } else {
            Some(len.saturating_mul(8))
        };
        let scalingrpn = expr.map(infix_to_rpn).filter(|r| !r.is_empty() && r != "x");
        let pname = unique_name(format_op2_param_name(&p.name, units));
        visible_names.insert(p.id.clone(), (units.to_string(), pname.clone()));
        logged.push(EmittedParam {
            comment: format!("{} - {} ({})", p.id, p.name, units),
            paramname: pname,
            paramid: Some(addr),
            databits,
            offsetbits: None,
            isfloat,
            scalingrpn,
            sampgroup: sel.sampgroup.min(15),
            is_visible: true,
        });
    }

    // Pass 2: emit calculated (`<depends>`) parameters + any missing hidden dependencies
    for sel in &selected {
        let Some(p) = param_by_id.get(sel.id.as_str()) else {
            continue;
        };
        if !p.depends {
            continue;
        }
        let conv = pick_conversion(p, sel.units.as_deref());
        let units = conv.map(|c| c.units.as_str()).unwrap_or(p.unit.as_str());
        let expr = conv
            .map(|c| c.expr.as_str())
            .filter(|e| !e.is_empty())
            .or(p.expr.as_deref())
            .unwrap_or("");
        if expr.is_empty() {
            warnings.push(format!(
                "{} ({}) has no conversion expression",
                p.id, p.name
            ));
            continue;
        }

        let mut rpn = infix_to_rpn(expr);
        let mut ok = true;
        for ref_id in &p.depends_refs {
            let want_u = extract_ref_units(expr, ref_id);
            let ref_name = if let Some((vis_u, vis_name)) = visible_names.get(ref_id) {
                if want_u
                    .as_deref()
                    .is_none_or(|wu| wu.eq_ignore_ascii_case(vis_u))
                {
                    Some(vis_name.clone())
                } else {
                    None
                }
            } else {
                None
            };

            let resolved_name = if let Some(n) = ref_name {
                n
            } else if let Some(rp) = param_by_id.get(ref_id.as_str()) {
                let rc = pick_conversion(rp, want_u.as_deref());
                let ru = rc.map(|c| c.units.as_str()).unwrap_or(rp.unit.as_str());
                let re = rc
                    .map(|c| c.expr.as_str())
                    .filter(|e| !e.is_empty())
                    .or(rp.expr.as_deref());
                let rstorage = rc.map(|c| c.storagetype.as_str()).unwrap_or("");
                let key = format!("{}:{ru}", rp.id);
                if let Some(existing) = hidden.get(&key) {
                    existing.paramname.clone()
                } else {
                    let (raddr, rlen, ris_ecu) = if rp.ecu_addresses.is_empty() {
                        (rp.address, rp.len, false)
                    } else if let Some(b) = rp
                        .ecu_addresses
                        .iter()
                        .find(|b| b.ecu_ids.iter().any(|i| i == &ecu_lower))
                    {
                        (b.address, b.len, true)
                    } else {
                        warnings.push(format!(
                            "dependency {} of {} has no address for ECU '{}'",
                            ref_id, p.id, opts.ecu_id
                        ));
                        ok = false;
                        continue;
                    };
                    let risfloat = rstorage.eq_ignore_ascii_case("float") || (ris_ecu && rlen == 4);
                    let rbits = if risfloat {
                        None
                    } else {
                        Some(rlen.saturating_mul(8))
                    };
                    let rrpn = re.map(infix_to_rpn).filter(|r| !r.is_empty() && r != "x");
                    let hname = unique_name(format_op2_param_name(&rp.name, ru));
                    hidden.insert(
                        key,
                        EmittedParam {
                            comment: format!("{} - {} ({})", rp.id, rp.name, ru),
                            paramname: hname.clone(),
                            paramid: Some(raddr),
                            databits: rbits,
                            offsetbits: None,
                            isfloat: risfloat,
                            scalingrpn: rrpn,
                            sampgroup: 0,
                            is_visible: false,
                        },
                    );
                    hname
                }
            } else {
                warnings.push(format!("missing dependency {} for {}", ref_id, p.id));
                ok = false;
                continue;
            };

            rpn = replace_ref_in_rpn(&rpn, ref_id, &resolved_name);
        }

        if ok {
            let pname = unique_name(format_op2_param_name(&p.name, units));
            calculated.push(EmittedParam {
                comment: format!("{} - {} ({})", p.id, p.name, units),
                paramname: pname,
                paramid: None,
                databits: None,
                offsetbits: None,
                isfloat: false,
                scalingrpn: Some(rpn),
                sampgroup: sel.sampgroup.min(15),
                is_visible: true,
            });
        }
    }

    // Trigger prerequisites (hidden parameter if needed)
    let mut trigger_rpm_name = String::from("Engine_Speed(rpm)");
    match opts.trigger {
        LogCfgTrigger::Defogger => {
            hidden
                .entry("trigger:defogger".into())
                .or_insert_with(|| EmittedParam {
                    comment: "Defogger Switch Trigger".into(),
                    paramname: "defogger_trigger".into(),
                    paramid: Some(0x64),
                    databits: Some(1),
                    offsetbits: Some(5),
                    isfloat: false,
                    scalingrpn: None,
                    sampgroup: 0,
                    is_visible: false,
                });
        }
        LogCfgTrigger::EngineRunning => {
            // Reuse P8 (Engine Speed) if already selected in rpm; otherwise add hidden P8
            if let Some((u, name)) = visible_names.get("P8") {
                if u.eq_ignore_ascii_case("rpm") {
                    trigger_rpm_name = name.clone();
                } else {
                    let hname = unique_name("Engine_Speed(rpm)".into());
                    trigger_rpm_name = hname.clone();
                    hidden
                        .entry("trigger:rpm".into())
                        .or_insert_with(|| EmittedParam {
                            comment: "P8 - Engine Speed (rpm) [trigger]".into(),
                            paramname: hname,
                            paramid: Some(0x0E),
                            databits: Some(16),
                            offsetbits: None,
                            isfloat: false,
                            scalingrpn: Some("x,0.25,*".into()),
                            sampgroup: 0,
                            is_visible: false,
                        });
                }
            } else {
                let hname = unique_name("Engine_Speed(rpm)".into());
                trigger_rpm_name = hname.clone();
                hidden
                    .entry("trigger:rpm".into())
                    .or_insert_with(|| EmittedParam {
                        comment: "P8 - Engine Speed (rpm) [trigger]".into(),
                        paramname: hname,
                        paramid: Some(0x0E),
                        databits: Some(16),
                        offsetbits: None,
                        isfloat: false,
                        scalingrpn: Some("x,0.25,*".into()),
                        sampgroup: 0,
                        is_visible: false,
                    });
            }
        }
        LogCfgTrigger::AlwaysOn => {}
    }

    let param_count = logged.len() + hidden.len() + calculated.len();
    if param_count > OP2_MAX_PARAMS {
        warnings.push(format!(
            "total parameters ({param_count}) exceeds OpenPort 2.0 limit of {OP2_MAX_PARAMS}"
        ));
    }

    // Render logcfg.txt
    let mut out = String::new();
    out.push_str(";------------------------------ABOUT------------------------------;\n");
    out.push_str("; Generated by RLiveTuner for Tactrix OpenPort 2.0 standalone     ;\n");
    out.push_str("; microSD logging. Save as logcfg.txt in the root of the SD card. ;\n");
    if !opts.ecu_id.trim().is_empty() {
        out.push_str(&format!(
            "; ECU ID: {:<55} ;\n",
            opts.ecu_id.trim().to_ascii_uppercase()
        ));
    }
    if !def.version.is_empty() {
        out.push_str(&format!("; Logger Defs: v{:<48} ;\n", def.version));
    }
    out.push_str(";-----------------------------------------------------------------;\n\n");

    if opts.debug_noout {
        out.push_str("debug = noout\n\n");
    }
    out.push_str(&format!("type = {}\n", opts.protocol.as_str()));
    if opts.zero_sample_count {
        out.push_str("zerosamplecount = 1\n");
    }
    if opts.zero_time_count {
        out.push_str("zerotimecount = 1\n");
    }
    out.push('\n');

    out.push_str(";--------------------LOGGED PARAMETERS--------------------;\n\n");
    for p in &logged {
        p.write_to(&mut out);
    }

    if !hidden.is_empty() {
        out.push_str(";----------------HIDDEN/TRIGGER PARAMETERS----------------;\n\n");
        for p in hidden.values() {
            p.write_to(&mut out);
        }
    }

    if !calculated.is_empty() {
        out.push_str(";------------------CALCULATED PARAMETERS------------------;\n\n");
        out.push_str("type = calc\n\n");
        for p in &calculated {
            p.write_to(&mut out);
        }
    }

    match opts.trigger {
        LogCfgTrigger::Defogger => {
            out.push_str(";-------------------------TRIGGER-------------------------;\n");
            out.push_str("; Start log when defogger_trigger == 1\n");
            out.push_str("conditionrpn = defogger_trigger,1,==\n");
            out.push_str("action = start\n\n");
            out.push_str("; Stop log when defogger_trigger == 0\n");
            out.push_str("conditionrpn = defogger_trigger,0,==\n");
            out.push_str("action = stop\n");
        }
        LogCfgTrigger::EngineRunning => {
            out.push_str(";-------------------------TRIGGER-------------------------;\n");
            out.push_str("; Start log when RPM > 0\n");
            out.push_str(&format!("conditionrpn = {trigger_rpm_name},0,>\n"));
            out.push_str("action = start\n\n");
            out.push_str("; Stop log when RPM == 0\n");
            out.push_str(&format!("conditionrpn = {trigger_rpm_name},0,==\n"));
            out.push_str("action = stop\n");
        }
        LogCfgTrigger::AlwaysOn => {}
    }

    LogCfgOutput {
        text: out,
        param_count,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINI_DEFS: &str = r#"<logger>
  <protocols>
    <protocol id="SSM">
      <parameters>
        <parameter id="P8" name="Engine Speed">
          <address length="2">0x00000E</address>
          <conversions>
            <conversion units="rpm" expr="x/4" format="0"/>
          </conversions>
        </parameter>
        <parameter id="P2" name="Coolant Temperature">
          <address>0x000008</address>
          <conversions>
            <conversion units="F" expr="32+9*(x-40)/5" format="0"/>
            <conversion units="C" expr="x-40" format="0"/>
          </conversions>
        </parameter>
        <parameter id="P13" name="Throttle Opening Angle">
          <address>0x000015</address>
          <conversions>
            <conversion units="%" expr="x*100/255" format="0.00"/>
          </conversions>
        </parameter>
        <parameter id="P58" name="Injector Duty Cycle">
          <depends>
            <ref parameter="P8"/>
            <ref parameter="P13"/>
          </depends>
          <conversions>
            <conversion units="%" expr="[P8:rpm]*[P13:%]/1200" format="0.00"/>
          </conversions>
        </parameter>
      </parameters>
      <switches>
        <switch id="S20" name="Clutch Switch" byte="0x000121" bit="7"/>
      </switches>
      <ecuparams>
        <ecuparam id="E2" name="Engine Load (Direct)*">
          <ecu id="52125A5007">
            <address length="4">0xFF6578</address>
          </ecu>
          <conversions>
            <conversion units="g/rev" expr="x" storagetype="float" format="0.00"/>
          </conversions>
        </ecuparam>
      </ecuparams>
    </protocol>
  </protocols>
</logger>"#;

    #[test]
    fn infix_to_rpn_handles_precedence_parens_and_unary_minus() {
        assert_eq!(infix_to_rpn("x/4"), "x,4,/");
        assert_eq!(infix_to_rpn("32+9*(x-40)/5"), "32,9,x,40,-,*,5,/,+");
        assert_eq!(infix_to_rpn("x*100/255"), "x,100,*,255,/");
        assert_eq!(infix_to_rpn("-x+1"), "0,x,-,1,+");
        assert_eq!(infix_to_rpn("x*-0.5"), "x,-0.5,*");
    }

    #[test]
    fn generate_logcfg_emits_params_hidden_deps_calc_and_trigger() {
        let def =
            LoggerDef::load_from_bytes("logger_STD_EN_v290.xml", MINI_DEFS.as_bytes()).unwrap();
        assert_eq!(def.ecu_ids(), vec!["52125A5007"]);

        let opts = LogCfgOptions {
            ecu_id: "52125A5007".into(),
            protocol: LogCfgProtocol::SsmCan,
            trigger: LogCfgTrigger::Defogger,
            zero_sample_count: true,
            zero_time_count: true,
            debug_noout: false,
            selected: vec![
                LogCfgParamSelection {
                    id: "P8".into(),
                    units: Some("rpm".into()),
                    sampgroup: 0,
                },
                LogCfgParamSelection {
                    id: "P2".into(),
                    units: Some("C".into()),
                    sampgroup: 2,
                },
                LogCfgParamSelection {
                    id: "E2".into(),
                    units: None,
                    sampgroup: 0,
                },
                LogCfgParamSelection {
                    id: "P58".into(),
                    units: None,
                    sampgroup: 0,
                },
                LogCfgParamSelection {
                    id: "S20".into(),
                    units: None,
                    sampgroup: 0,
                },
            ],
        };

        let out = generate_logcfg(&def, &opts);
        assert!(
            out.warnings.is_empty(),
            "unexpected warnings: {:?}",
            out.warnings
        );
        assert!(out.text.contains("type = ssmcan\n"));
        assert!(out.text.contains("zerosamplecount = 1\n"));
        assert!(out.text.contains("zerotimecount = 1\n"));
        assert!(out.text.contains(
            "paramname = Engine_Speed(rpm)\nparamid = 0xE\ndatabits = 16\nscalingrpn = x,4,/\n"
        ));
        assert!(out.text.contains("paramname = Coolant_Temperature(C)\nparamid = 0x8\nscalingrpn = x,40,-\nsampgroup = 2\n"));
        assert!(out.text.contains(
            "paramname = Engine_Load_(Direct)*(g/rev)\nparamid = 0xFF6578\nisfloat = 1\n"
        ));
        assert!(out.text.contains(
            "paramname = Clutch_Switch\nparamid = 0x121\ndatabits = 1\noffsetbits = 7\n"
        ));
        // P13 was NOT selected, so P58's dependency must be emitted as hidden (isvisible = 0)
        assert!(out.text.contains("paramname = Throttle_Opening_Angle(%)\nparamid = 0x15\nscalingrpn = x,100,*,255,/\nisvisible = 0\n"));
        // Calculated section
        assert!(out.text.contains("type = calc\n\n"));
        assert!(out.text.contains("paramname = Injector_Duty_Cycle(%)\nscalingrpn = Engine_Speed(rpm),Throttle_Opening_Angle(%),*,1200,/\n"));
        // Defogger trigger
        assert!(
            out.text
                .contains("conditionrpn = defogger_trigger,1,==\naction = start\n")
        );
        assert!(
            out.text
                .contains("conditionrpn = defogger_trigger,0,==\naction = stop\n")
        );
    }

    #[test]
    fn parse_romraider_profile_xml_extracts_selected_entries() {
        let profile = br#"<profile>
          <parameters>
            <parameter id="P8" livedata="selected" units="rpm"/>
            <parameter id="P2" livedata="none" units="F"/>
            <parameter id="E2" livedata="selected" units="g/rev"/>
          </parameters>
          <switches>
            <switch id="S20" livedata="selected"/>
          </switches>
        </profile>"#;
        let sel = parse_romraider_profile_xml(profile).unwrap();
        assert_eq!(sel.len(), 3);
        assert_eq!(sel[0].id, "P8");
        assert_eq!(sel[0].units.as_deref(), Some("rpm"));
        assert_eq!(sel[1].id, "E2");
        assert_eq!(sel[2].id, "S20");
    }
}
