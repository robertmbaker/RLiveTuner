//! Tactrix OpenPort 2.0 standalone SD-card `logcfg.txt` generator.
//!
//! Converts selected RomRaider logger definition parameters (protocol `P*`,
//! per-ECU `E*`, switches `S*`, and calculated `<depends>` parameters) into a
//! ready-to-drop `logcfg.txt` for an OpenPort 2.0 microSD card, modeled after
//! `hunterjm/openport-logcfg` and Tactrix's official OpenPort 2.0 standalone
//! logging specification.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::error::Result;
use crate::loggerdef::{LoggerConversion, LoggerDef, LoggerParam, LoggerSwitch};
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
            && let Some(id) = n.attr("id")
        {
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
    if let Some(u) = want_units
        && let Some(c) = p
            .conversions
            .iter()
            .find(|c| c.units.eq_ignore_ascii_case(u))
    {
        return Some(c);
    }
    p.conversions.first()
}

/// Units and formula of the chosen conversion, else the parameter's own.
fn units_and_expr<'a>(
    p: &'a LoggerParam,
    conv: Option<&'a LoggerConversion>,
) -> (&'a str, Option<&'a str>) {
    let units = conv.map_or(p.unit.as_str(), |c| c.units.as_str());
    let expr = conv
        .map(|c| c.expr.as_str())
        .filter(|e| !e.is_empty())
        .or(p.expr.as_deref());
    (units, expr)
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

#[derive(Debug, Clone, Default)]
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
        } else if let Some(bits) = self.databits
            && bits != 8
        {
            out.push_str(&format!("databits = {bits}\n"));
        }
        if let Some(off) = self.offsetbits {
            out.push_str(&format!("offsetbits = {off}\n"));
        }
        if let Some(ref rpn) = self.scalingrpn
            && !rpn.is_empty()
            && rpn != "x"
        {
            out.push_str(&format!("scalingrpn = {rpn}\n"));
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

/// The entries of a `logcfg.txt` while it is put together.
struct Builder<'a> {
    opts: &'a LogCfgOptions,
    /// in lower case, as the definitions list them
    ecu: String,
    params: HashMap<&'a str, &'a LoggerParam>,
    logged: Vec<EmittedParam>,
    hidden: BTreeMap<String, EmittedParam>,
    calculated: Vec<EmittedParam>,
    warnings: Vec<String>,
    /// (units, paramname) of the logged parameters by id, so calculated
    /// ones can reuse them instead of duplicating them as hidden.
    visible_names: HashMap<String, (String, String)>,
    used_paramnames: HashSet<String>,
}

impl Builder<'_> {
    fn unique_name(&mut self, base: String) -> String {
        if self.used_paramnames.insert(base.clone()) {
            return base;
        }
        for i in 2..=99 {
            let cand = format!("{base}_{i}");
            if self.used_paramnames.insert(cand.clone()) {
                return cand;
            }
        }
        base
    }

    /// An entry read from the ECU, or `None` without an address for it.
    fn read_from_ecu(
        &mut self,
        p: &LoggerParam,
        conv: Option<&LoggerConversion>,
    ) -> Option<EmittedParam> {
        let (address, len) = p.address_for(&self.ecu)?;
        let (units, expr) = units_and_expr(p, conv);
        let isfloat = conv.is_some_and(|c| c.storagetype.eq_ignore_ascii_case("float"))
            || (!p.ecu_addresses.is_empty() && len == 4);
        Some(EmittedParam {
            comment: format!("{} - {} ({})", p.id, p.name, units),
            paramname: self.unique_name(format_op2_param_name(&p.name, units)),
            paramid: Some(address),
            databits: (!isfloat).then(|| len.saturating_mul(8)),
            isfloat,
            scalingrpn: expr.map(infix_to_rpn),
            ..Default::default()
        })
    }

    fn add_switch(&mut self, sw: &LoggerSwitch, sel: &LogCfgParamSelection) {
        let paramname = self.unique_name(format_op2_param_name(&sw.name, ""));
        self.logged.push(EmittedParam {
            comment: format!("{} - {}", sw.id, sw.name),
            paramname,
            paramid: Some(sw.byte_addr),
            databits: Some(1),
            offsetbits: Some(sw.bit),
            sampgroup: sel.sampgroup.min(15),
            is_visible: true,
            ..Default::default()
        });
    }

    fn add_logged(&mut self, p: &LoggerParam, sel: &LogCfgParamSelection) {
        let conv = pick_conversion(p, sel.units.as_deref());
        let Some(mut entry) = self.read_from_ecu(p, conv) else {
            self.warnings.push(format!(
                "{} ({}) has no address for ECU '{}'",
                p.id, p.name, self.opts.ecu_id
            ));
            return;
        };
        entry.sampgroup = sel.sampgroup.min(15);
        entry.is_visible = true;
        let units = units_and_expr(p, conv).0.to_string();
        self.visible_names
            .insert(p.id.clone(), (units, entry.paramname.clone()));
        self.logged.push(entry);
    }

    /// A calculated (`<depends>`) parameter, plus the hidden entries it needs.
    fn add_calculated(&mut self, p: &LoggerParam, sel: &LogCfgParamSelection) {
        let conv = pick_conversion(p, sel.units.as_deref());
        let (units, expr) = units_and_expr(p, conv);
        let expr = expr.unwrap_or("");
        if expr.is_empty() {
            self.warnings.push(format!(
                "{} ({}) has no conversion expression",
                p.id, p.name
            ));
            return;
        }
        let mut rpn = infix_to_rpn(expr);
        let mut complete = true;
        for ref_id in &p.depends_refs {
            match self.dependency(p, expr, ref_id) {
                Ok(name) => rpn = replace_ref_in_rpn(&rpn, ref_id, &name),
                Err(warning) => {
                    self.warnings.push(warning);
                    complete = false;
                }
            }
        }
        if complete {
            let paramname = self.unique_name(format_op2_param_name(&p.name, units));
            self.calculated.push(EmittedParam {
                comment: format!("{} - {} ({})", p.id, p.name, units),
                paramname,
                scalingrpn: Some(rpn),
                sampgroup: sel.sampgroup.min(15),
                is_visible: true,
                ..Default::default()
            });
        }
    }

    /// The name `p` uses for `ref_id`: a logged entry in the right units, or
    /// else a hidden one.
    fn dependency(
        &mut self,
        p: &LoggerParam,
        expr: &str,
        ref_id: &str,
    ) -> std::result::Result<String, String> {
        let want_units = extract_ref_units(expr, ref_id);
        if let Some((units, name)) = self.visible_names.get(ref_id)
            && want_units
                .as_deref()
                .is_none_or(|want| want.eq_ignore_ascii_case(units))
        {
            return Ok(name.clone());
        }
        let Some(&source) = self.params.get(ref_id) else {
            return Err(format!("missing dependency {} for {}", ref_id, p.id));
        };
        let conv = pick_conversion(source, want_units.as_deref());
        let key = format!("{}:{}", source.id, units_and_expr(source, conv).0);
        if let Some(existing) = self.hidden.get(&key) {
            return Ok(existing.paramname.clone());
        }
        let Some(entry) = self.read_from_ecu(source, conv) else {
            return Err(format!(
                "dependency {} of {} has no address for ECU '{}'",
                ref_id, p.id, self.opts.ecu_id
            ));
        };
        let name = entry.paramname.clone();
        self.hidden.insert(key, entry);
        Ok(name)
    }

    /// The hidden entry the trigger tests, unless a logged one will do.
    /// Returns the engine speed's name.
    fn add_trigger(&mut self) -> String {
        match self.opts.trigger {
            LogCfgTrigger::Defogger => {
                self.hidden.insert(
                    "trigger:defogger".into(),
                    EmittedParam {
                        comment: "Defogger Switch Trigger".into(),
                        paramname: "defogger_trigger".into(),
                        paramid: Some(0x64),
                        databits: Some(1),
                        offsetbits: Some(5),
                        ..Default::default()
                    },
                );
            }
            LogCfgTrigger::EngineRunning => {
                // Reuse P8 (Engine Speed) if already selected in rpm; otherwise add hidden P8
                let selected = self.visible_names.get("P8");
                if let Some((_, name)) = selected.filter(|(u, _)| u.eq_ignore_ascii_case("rpm")) {
                    return name.clone();
                }
                let name = self.unique_name("Engine_Speed(rpm)".into());
                self.hidden.insert(
                    "trigger:rpm".into(),
                    EmittedParam {
                        comment: "P8 - Engine Speed (rpm) [trigger]".into(),
                        paramname: name.clone(),
                        paramid: Some(0x0E),
                        databits: Some(16),
                        scalingrpn: Some("x,0.25,*".into()),
                        ..Default::default()
                    },
                );
                return name;
            }
            LogCfgTrigger::AlwaysOn => {}
        }
        String::new()
    }

    fn render(&self, version: &str, rpm_name: &str) -> String {
        let opts = self.opts;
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
        if !version.is_empty() {
            out.push_str(&format!("; Logger Defs: v{version:<48} ;\n"));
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
        for p in &self.logged {
            p.write_to(&mut out);
        }
        if !self.hidden.is_empty() {
            out.push_str(";----------------HIDDEN/TRIGGER PARAMETERS----------------;\n\n");
            for p in self.hidden.values() {
                p.write_to(&mut out);
            }
        }
        if !self.calculated.is_empty() {
            out.push_str(";------------------CALCULATED PARAMETERS------------------;\n\n");
            out.push_str("type = calc\n\n");
            for p in &self.calculated {
                p.write_to(&mut out);
            }
        }
        write_trigger(opts.trigger, rpm_name, &mut out);
        out
    }
}

fn write_trigger(trigger: LogCfgTrigger, rpm_name: &str, out: &mut String) {
    match trigger {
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
            out.push_str(&format!("conditionrpn = {rpm_name},0,>\n"));
            out.push_str("action = start\n\n");
            out.push_str("; Stop log when RPM == 0\n");
            out.push_str(&format!("conditionrpn = {rpm_name},0,==\n"));
            out.push_str("action = stop\n");
        }
        LogCfgTrigger::AlwaysOn => {}
    }
}

/// Generate an OpenPort 2.0 standalone `logcfg.txt` from a `LoggerDef` and options.
pub fn generate_logcfg(def: &LoggerDef, opts: &LogCfgOptions) -> LogCfgOutput {
    let switches: HashMap<&str, &LoggerSwitch> =
        def.switches.iter().map(|s| (s.id.as_str(), s)).collect();

    // Sort selected IDs naturally (P* before E* before S*)
    let mut selected = opts.selected.clone();
    selected.sort_by_key(|a| param_id_sort_key(&a.id));
    selected.dedup_by(|a, b| a.id == b.id);

    let mut cfg = Builder {
        opts,
        ecu: opts.ecu_id.trim().to_ascii_lowercase(),
        params: def.params.iter().map(|p| (p.id.as_str(), p)).collect(),
        logged: Vec::new(),
        hidden: BTreeMap::new(),
        calculated: Vec::new(),
        warnings: Vec::new(),
        visible_names: HashMap::new(),
        used_paramnames: HashSet::new(),
    };
    for sel in &selected {
        if let Some(sw) = switches.get(sel.id.as_str()) {
            cfg.add_switch(sw, sel);
            continue;
        }
        match cfg.params.get(sel.id.as_str()).copied() {
            // below, once the names they can reuse are known
            Some(p) if p.depends => {}
            Some(p) => cfg.add_logged(p, sel),
            None => cfg
                .warnings
                .push(format!("unknown parameter ID {}", sel.id)),
        }
    }
    for sel in &selected {
        let p = cfg.params.get(sel.id.as_str()).copied();
        if let Some(p) = p.filter(|p| p.depends) {
            cfg.add_calculated(p, sel);
        }
    }
    let rpm_name = cfg.add_trigger();

    let param_count = cfg.logged.len() + cfg.hidden.len() + cfg.calculated.len();
    if param_count > OP2_MAX_PARAMS {
        cfg.warnings.push(format!(
            "total parameters ({param_count}) exceeds OpenPort 2.0 limit of {OP2_MAX_PARAMS}"
        ));
    }
    LogCfgOutput {
        text: cfg.render(&def.version, &rpm_name),
        param_count,
        warnings: cfg.warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINI_DEFS: &str = include_str!("../tests/data/mini_logger.xml");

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
