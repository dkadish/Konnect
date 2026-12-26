//! `design_review` toolset — AI-powered design audits.
//!
//! Analyzes schematic and PCB files for common design issues. Returns structured
//! findings that Claude can explain, prioritize, and suggest fixes for.
//!
//! These tools work on the S-expression files directly — no KiCAD running required.

use super::cli;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::sch_design_nets::{DesignNets, DesignPin, NetId, SchematicSheetInstance};
use crate::tools::{
    get_path, invalid_arg, opt_u32, project_name_for, sch_hierarchy, ToolContext, ToolDef,
};
use konnect_schematic_editor as cse;
use konnect_sexp::{
    parser::parse_sexp,
    schematic::{
        extract_all_net_labels, extract_lib_pins, extract_lib_pins_for_unit,
        extract_symbol_instances, find_lib_symbol, read_schematic, LabelKind, LibPin,
        SymbolInstance,
    },
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use tracing::info;

// ─── Tool definitions ─────────────────────────────────────────────────────────

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "audit_decoupling",
            "Audit schematic connectivity between IC power nets and decoupling capacitors. \
             Reports the capacitance found on each power net. No capacitor is an error; less \
             than 100nF on the pin's sheet, or capacitors only on other sheets, is a warning. \
             This does not inspect PCB placement distance; use PCB clearance/placement tools \
             for a physical review. Defaults to one file; set schematic_scope to 'hierarchy' \
             to audit every reachable sheet instance.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file" },
                    "schematic_scope": {
                        "type": "string",
                        "enum": ["file", "hierarchy"],
                        "description": "Audit only the supplied file (default) or every reachable hierarchy instance",
                        "default": "file"
                    }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_audit_decoupling(args, ctx).await }
        ),
        tool!(
            "audit_connections",
            "Check for common connection mistakes: missing pull-ups on I2C/reset, \
             missing series resistors on LEDs, floating inputs, outputs shorted together. \
             A multi-function pin wired as a data line is not treated as a reset pin and is \
             listed in pins_not_treated_as_reset. Defaults to one file; set schematic_scope to 'hierarchy' to audit every \
             reachable sheet instance.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file" },
                    "schematic_scope": {
                        "type": "string",
                        "enum": ["file", "hierarchy"],
                        "description": "Audit only the supplied file (default) or every reachable hierarchy instance",
                        "default": "file"
                    }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_audit_connections(args, ctx).await }
        ),
        tool!(
            "audit_power_rails",
            "Check power rail integrity: missing bulk capacitance, no test points on power rails, \
             voltage regulator output caps missing. Defaults to one file; set schematic_scope \
             to 'hierarchy' to judge each rail once across every reachable sheet instance; a \
             single file cannot show capacitors that are on other sheets.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file" },
                    "schematic_scope": {
                        "type": "string",
                        "enum": ["file", "hierarchy"],
                        "description": "Audit only the supplied file (default) or every reachable hierarchy instance",
                        "default": "file"
                    }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_audit_power_rails(args, ctx).await }
        ),
        tool!(
            "audit_manufacturing",
            "DFM checks for the configured fab house: component spacing, silkscreen overlap, \
             via-in-pad, acid traps, board outline issues.",
            json!({
                "type": "object",
                "properties": {
                    "board": { "type": "string", "description": "Path to .kicad_pcb file" },
                    "fab_house": {
                        "type": "string",
                        "description": "Target manufacturer: 'jlcpcb' (default), 'pcbway', 'oshpark'",
                        "default": "jlcpcb"
                    }
                },
                "required": ["board"]
            }),
            |args, ctx| async move { handle_audit_manufacturing(args, ctx).await }
        ),
        tool!(
            "run_design_review",
            "Run all available audit checks and produce a consolidated design review report. \
             Audits every reachable schematic sheet, and when a board is supplied also runs \
             KiCAD's DRC, folding its errors, unconnected items and schematic-parity findings \
             into the verdict. Reports status, coverage, and diagnostics. Returns an INCOMPLETE \
             verdict instead of approval when coverage is partial, when an audit failed, or \
             when DRC could not run. The response is kept to 20,000 characters: verdict, \
             coverage, diagnostics and counts by severity and rule are always whole (long \
             diagnostics can exceed the limit), then the most serious findings that fit, with \
             the number omitted. Page through the rest with 'offset', or set 'output' to write \
             every finding to a file. This is the tool to call when the user asks 'is my board \
             ready?' or 'review my design'.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file" },
                    "board": { "type": "string", "description": "Path to .kicad_pcb file (optional)" },
                    "severity_filter": {
                        "type": "string",
                        "description": "Minimum severity to include: 'error', 'warning' (default), 'info'",
                        "default": "warning"
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Findings to skip, most serious first. Use findings_page.next_offset from the previous response; each page reruns the review",
                        "default": 0
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum findings to return. Fewer are returned when they would not fit the response size limit"
                    },
                    "output": {
                        "type": "string",
                        "description": "Optional path of a JSON report to write, holding every finding at or above severity_filter. Replaces an existing file; refuses KiCAD design files"
                    }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_run_design_review(args, ctx).await }
        ),
        tool!(
            "check_bom_health",
            "Analyze the BOM for supply chain risks: parts with no MPN, lifecycle warnings, \
             low stock, parts not available from preferred distributors. Defaults to one \
             file; set schematic_scope to 'hierarchy' to audit every reachable sheet instance.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file" },
                    "schematic_scope": {
                        "type": "string",
                        "enum": ["file", "hierarchy"],
                        "description": "Audit only the supplied file (default) or every reachable hierarchy instance",
                        "default": "file"
                    }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_check_bom_health(args, ctx).await }
        ),
    ]
}

// ─── Audit types ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, serde::Serialize)]
struct AuditFinding {
    severity: &'static str, // "error", "warning", "info"
    /// Stable identifier of the check, so findings can be counted by kind
    /// without parsing `issue`.
    rule: &'static str,
    category: &'static str, // "decoupling", "connection", "power", "dfm", "bom"
    component: Option<String>,
    issue: String,
    recommendation: String,
}

#[derive(Clone, Copy)]
enum StandaloneSchematicAudit {
    Decoupling,
    Connections,
    PowerRails,
    BomHealth,
}

impl StandaloneSchematicAudit {
    fn name(self) -> &'static str {
        match self {
            Self::Decoupling => "decoupling",
            Self::Connections => "connections",
            Self::PowerRails => "power_rails",
            Self::BomHealth => "bom_health",
        }
    }

    /// This audit's body for each sheet of `design`, in the order it was read.
    fn run(self, design: &DesignNets) -> Vec<anyhow::Result<Value>> {
        let facts = NetFacts::collect(design);
        let sheets = 0..design.sheets.len();
        match self {
            Self::Decoupling => sheets
                .map(|sheet| Ok(audit_sheet_decoupling(design, &facts, sheet)))
                .collect(),
            Self::Connections => sheets
                .map(|sheet| Ok(audit_sheet_connections(design, &facts, sheet)))
                .collect(),
            Self::PowerRails => audit_design_power_rails(design, &facts)
                .into_iter()
                .map(Ok)
                .collect(),
            Self::BomHealth => sheets
                .map(|sheet| check_file_bom_health(&design.sheets[sheet].instance.path))
                .collect(),
        }
    }
}

async fn handle_audit_decoupling(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    handle_scoped_schematic_audit(StandaloneSchematicAudit::Decoupling, args, ctx).await
}

async fn handle_audit_connections(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    handle_scoped_schematic_audit(StandaloneSchematicAudit::Connections, args, ctx).await
}

async fn handle_audit_power_rails(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    handle_scoped_schematic_audit(StandaloneSchematicAudit::PowerRails, args, ctx).await
}

async fn handle_check_bom_health(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    handle_scoped_schematic_audit(StandaloneSchematicAudit::BomHealth, args, ctx).await
}

// ─── Decoupling audit ────────────────────────────────────────────────────────

/// The least capacitance a power pin's net is expected to carry on its sheet.
const MIN_DECOUPLING_NF: f64 = 100.0;

fn audit_sheet_decoupling(design: &DesignNets, facts: &NetFacts, sheet: usize) -> Value {
    let audited = &design.sheets[sheet];
    info!(schematic = %audited.instance.path.display(), "[BETA] Running decoupling audit");

    let mut findings = Vec::new();
    let mut pass_count = 0;
    let mut total_power_pins = 0;
    let mut nets: Vec<(NetId, Vec<String>)> = Vec::new();

    // For each IC (non-passive, non-connector component), check power pins
    for unit in &audited.units {
        let inst = &unit.instance;
        let is_passive = inst.lib_id.contains("R_")
            || inst.lib_id.contains("C_")
            || inst.lib_id.contains("L_")
            || inst.lib_id.contains("D_");
        let is_connector = inst.lib_id.contains("Conn_")
            || inst.lib_id.contains("Jack")
            || inst.lib_id.contains("Header");

        if is_passive || is_connector {
            continue;
        }

        for DesignPin { pin, net, .. } in &unit.pins {
            // By name: VCC, VDD, VBUS, 3V3 and the like.
            if !is_power_pin_name(&pin.name) {
                continue;
            }
            total_power_pins += 1;
            let label = format!("{}.{}", inst.reference, pin.number);
            match nets.iter_mut().find(|(known, _)| known == net) {
                Some((_, pins)) => pins.push(label),
                None => nets.push((*net, vec![label])),
            }

            let finding = decoupling_finding(design, facts, sheet, inst, pin, *net);
            if finding
                .as_ref()
                .is_none_or(|finding| finding.severity == "info")
            {
                pass_count += 1;
            }
            findings.extend(finding);
        }
    }

    let nets: Vec<Value> = nets
        .into_iter()
        .map(|(net, power_pins)| {
            let found = facts.capacitance(net, Some(sheet));
            let elsewhere = facts.capacitance_elsewhere(net, sheet);
            json!({
                "net": design.name(net),
                "power_pins": power_pins,
                "capacitance_nf": found.total_nf,
                "largest_capacitor_nf": found.largest_nf,
                "capacitors": found.parts,
                "capacitors_on_other_sheets": elsewhere.parts.len(),
                "capacitance_on_other_sheets_nf": elsewhere.total_nf,
            })
        })
        .collect();

    json!({
        "audit": "decoupling",
        "scope": "schematic_connectivity",
        "pcb_distance_checked": false,
        "findings": findings,
        "power_pin_nets": nets,
        "pass_count": pass_count,
        "total_power_pins": total_power_pins,
        "summary": format!(
            "{}/{} power pins have decoupling. {} issues found.",
            pass_count, total_power_pins, findings.len()
        )
    })
}

/// What is wrong with one power pin's decoupling, if anything.
///
/// Only a net with no capacitor at all is an error. A capacitor on another
/// sheet, or a small one on this sheet, may well be deliberate, and the
/// schematic cannot say.
fn decoupling_finding(
    design: &DesignNets,
    facts: &NetFacts,
    sheet: usize,
    inst: &SymbolInstance,
    pin: &LibPin,
    net: NetId,
) -> Option<AuditFinding> {
    let on_net = design
        .name(net)
        .map(|name| format!(" (net: {name})"))
        .unwrap_or_default();
    let subject = format!("Power pin '{}' on {}{on_net}", pin.name, inst.reference);
    let recommendation = format!(
        "Add a 100nF ceramic capacitor close to {} pin '{}'",
        inst.reference, pin.name
    );
    let finding = |severity, rule, issue: String, recommendation| {
        Some(AuditFinding {
            severity,
            rule,
            category: "decoupling",
            component: Some(inst.reference.clone()),
            issue,
            recommendation,
        })
    };

    let here = facts.capacitance(net, Some(sheet));
    if here.parts.is_empty() {
        let elsewhere = facts.capacitance_elsewhere(net, sheet);
        if elsewhere.parts.is_empty() {
            let (severity, caveat) = absence(design, net, "error");
            return finding(
                severity,
                "power_pin_no_decoupling",
                format!(
                    "Power pin '{}' on {} has no decoupling capacitor{on_net}{caveat}",
                    pin.name, inst.reference
                ),
                recommendation,
            );
        }
        return finding(
            "warning",
            "power_pin_decoupled_on_other_sheet",
            format!(
                "{subject} has no decoupling capacitor on its own sheet; the net has {} on other sheets",
                elsewhere.describe()
            ),
            recommendation,
        );
    }
    if here.largest_nf >= MIN_DECOUPLING_NF {
        return None;
    }
    if here.unreadable > 0 {
        return finding(
            "info",
            "decoupling_value_unreadable",
            format!(
                "{subject} has {}, and the value of {} of them could not be read",
                here.describe(),
                here.unreadable
            ),
            "Check that the net has at least 100nF, and give each capacitor a value such as '100nF'"
                .to_string(),
        );
    }
    if here.total_nf < MIN_DECOUPLING_NF {
        return finding(
            "warning",
            "decoupling_below_100nf",
            format!("{subject} has only {} on its sheet", here.describe()),
            format!(
                "Check the datasheet of {}; 100nF per power pin is usual",
                inst.reference
            ),
        );
    }
    finding(
        "info",
        "no_single_100nf_capacitor",
        format!(
            "{subject} has {} on its sheet, but no single capacitor of 100nF or more",
            here.describe()
        ),
        format!(
            "Check that the capacitors shared by this net are enough for {}",
            inst.reference
        ),
    )
}

/// How far "nothing was found on this net" can be trusted, as the severity to
/// report it with and the words that say why it is not higher.
///
/// `severity` stands when every sheet was read and the net was followed to its
/// ends. Otherwise the part may exist where the audit could not look, so the
/// finding is kept but lowered.
fn absence(
    design: &DesignNets,
    net: NetId,
    severity: &'static str,
) -> (&'static str, &'static str) {
    if design.sheets.len() > 1 && design.continues_through_bus(net) {
        (
            "info",
            "; the net also goes through a bus to a sheet that was not read",
        )
    } else if !design.complete {
        (
            if severity == "error" {
                "warning"
            } else {
                "info"
            },
            " on the sheets that could be read",
        )
    } else {
        (severity, "")
    }
}

// ─── Connection audit ────────────────────────────────────────────────────────

fn audit_sheet_connections(design: &DesignNets, facts: &NetFacts, sheet: usize) -> Value {
    let audited = &design.sheets[sheet];
    info!(schematic = %audited.instance.path.display(), "[BETA] Running connection audit");

    let mut findings = Vec::new();
    let mut not_treated_as_reset = Vec::new();

    for unit in &audited.units {
        let inst = &unit.instance;
        let pins = &unit.pins;
        // Check for I2C pull-ups
        if has_i2c_pins(pins) {
            let named = |needle: &str| {
                pins.iter()
                    .find(|held| held.pin.name.to_uppercase().contains(needle))
            };

            for (pin_name, held) in [("SDA", named("SDA")), ("SCL", named("SCL"))] {
                let Some(net) = held.map(|held| held.net) else {
                    continue;
                };
                let Some(net_name) = design.name(net) else {
                    continue;
                };
                if !facts.pulled_up.contains(&net) {
                    let (severity, caveat) = absence(design, net, "warning");
                    findings.push(AuditFinding {
                        severity,
                        rule: "i2c_no_pull_up",
                        category: "connection",
                        component: Some(inst.reference.clone()),
                        issue: format!(
                            "I2C {} pin on {} (net: {}) has no pull-up resistor{caveat}",
                            pin_name, inst.reference, net_name
                        ),
                        recommendation: format!(
                            "Add a 4.7k pull-up resistor from {} to VCC",
                            net_name
                        ),
                    });
                }
            }
        }

        // Check for reset pins without pull-up
        for DesignPin { pin, net, .. } in pins {
            let name_upper = pin.name.to_uppercase();
            if !(name_upper.contains("RESET") || name_upper.contains("NRST") || name_upper == "RST")
                || name_upper.contains("OUT")
                || facts.pulled_up.contains(net)
            {
                continue;
            }
            let Some(net_name) = design.name(*net) else {
                continue;
            };
            let (severity, qualifier) = match reset_pin_use(design, inst, pin, *net) {
                ResetPinUse::Reset => ("warning", ""),
                ResetPinUse::Data(evidence) => {
                    not_treated_as_reset.push(json!({
                        "component": inst.reference,
                        "pin": pin.number,
                        "pin_name": pin.name,
                        "net": net_name,
                        "reason": evidence,
                    }));
                    continue;
                }
                ResetPinUse::Unclear => (
                    "info",
                    "; the pin has other functions, so this matters only if it is used as a reset",
                ),
            };
            let (severity, caveat) = absence(design, *net, severity);
            findings.push(AuditFinding {
                severity,
                rule: "reset_no_pull_up",
                category: "connection",
                component: Some(inst.reference.clone()),
                issue: format!(
                    "Reset pin '{}' on {} (net: {}) has no pull-up resistor{caveat}{qualifier}",
                    pin.name, inst.reference, net_name
                ),
                recommendation: format!(
                    "Add a 10k pull-up resistor from {} to VCC with 100nF cap to GND",
                    net_name
                ),
            });
        }
    }

    json!({
        "audit": "connections",
        "findings": findings,
        "pins_not_treated_as_reset": not_treated_as_reset,
        "summary": format!("{} connection issues found.", findings.len())
    })
}

/// What a pin with a reset function is wired as.
enum ResetPinUse {
    Reset,
    /// One of its data functions, with the evidence.
    Data(String),
    /// It has other functions and nothing says which one is used.
    Unclear,
}

/// Decide what a pin such as `~{HOLD}/~{RESET}/IO3` is used as.
///
/// A name that offers only a reset is a reset. One that offers more is judged
/// by its net: a net named like a reset settles it, and a data function needs
/// evidence of data, either in the net's name or in a pin at the other end that
/// can only be data. Anything else stays unclear.
fn reset_pin_use(
    design: &DesignNets,
    inst: &SymbolInstance,
    pin: &LibPin,
    net: NetId,
) -> ResetPinUse {
    let functions: Vec<&str> = pin.name.split('/').collect();
    if functions.iter().all(|function| names_a_reset(function))
        || design.aliases(net).any(names_a_reset)
    {
        return ResetPinUse::Reset;
    }
    if !functions.iter().any(|function| names_a_data_line(function)) {
        return ResetPinUse::Unclear;
    }
    if let Some(name) = design.aliases(net).find(|name| names_a_data_line(name)) {
        return ResetPinUse::Data(format!("the net is named '{name}'"));
    }
    design
        .sheets
        .iter()
        .flat_map(|sheet| &sheet.units)
        .filter(|unit| unit.instance.reference != inst.reference)
        .flat_map(|unit| unit.pins.iter().map(move |held| (unit, held)))
        .find(|(_, held)| held.net == net && held.pin.name.split('/').all(names_a_data_line))
        .map_or(ResetPinUse::Unclear, |(unit, held)| {
            ResetPinUse::Data(format!(
                "it is wired to data pin '{}' of {}",
                held.pin.name, unit.instance.reference
            ))
        })
}

/// The words of a pin or net name, uppercase: `QSPI_SD3` is `QSPI`, `SD3`.
fn name_words(name: &str) -> impl Iterator<Item = String> + '_ {
    name.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_uppercase)
}

fn names_a_reset(name: &str) -> bool {
    name_words(name).any(|word| {
        word.contains("RESET")
            || word.contains("NRST")
            || word.starts_with("RST")
            || word.ends_with("RST")
    })
}

/// Whether a name has a numbered data line (`IO3`, `SD3`, `D3`, `DQ3`) or a
/// serial data line in it.
fn names_a_data_line(name: &str) -> bool {
    name_words(name).any(|word| {
        let stem = word.trim_end_matches(|c: char| c.is_ascii_digit());
        if stem.len() < word.len() {
            ["IO", "SIO", "SD", "D", "DQ", "DAT", "DATA"].contains(&stem)
        } else {
            ["MOSI", "MISO", "SDI", "SDO"].contains(&stem)
        }
    })
}

// ─── Power rail audit ────────────────────────────────────────────────────────

/// Judge every rail once over the whole design, and return one body per sheet.
///
/// A rail's findings go to the first sheet that draws it, so the bodies add up
/// to one finding per fault. A sheet that only passes a rail through used to be
/// told that the rail had no capacitors, because they are on another sheet.
fn audit_design_power_rails(design: &DesignNets, facts: &NetFacts) -> Vec<Value> {
    info!("[BETA] Running power rail audit");
    let rails = power_rails(design);
    let mut findings: Vec<Vec<AuditFinding>> = vec![Vec::new(); design.sheets.len()];

    for rail in &rails {
        let PowerRail { net, name, .. } = rail;
        if rail.any_name_contains("GND") || rail.any_name_contains("VSS") {
            continue; // Ground nets don't need caps
        }

        if facts.capacitance(*net, None).parts.is_empty() {
            let (severity, caveat) = absence(design, *net, "error");
            findings[rail.sheets[0]].push(AuditFinding {
                severity,
                rule: "rail_no_decoupling",
                category: "power",
                component: None,
                issue: format!("Power rail '{name}' has no decoupling capacitors{caveat}"),
                recommendation: format!("Add at least one 100nF ceramic cap on the '{name}' rail"),
            });
        } else if !facts.bulk.contains(net) {
            let (severity, caveat) = absence(design, *net, "warning");
            findings[rail.sheets[0]].push(AuditFinding {
                severity,
                rule: "rail_no_bulk_capacitance",
                category: "power",
                component: None,
                issue: format!("Power rail '{name}' has no bulk capacitance (>= 10uF){caveat}"),
                recommendation: format!(
                    "Add a 10uF or larger electrolytic/ceramic cap on the '{name}' rail near the power source"
                ),
            });
        }
    }

    // Check for test points on power rails
    for rail in &rails {
        let PowerRail { net, name, .. } = rail;
        if rail.any_name_contains("GND") {
            continue;
        }
        if !facts.test_points.contains(net) {
            findings[rail.sheets[0]].push(AuditFinding {
                severity: "info",
                rule: "rail_no_test_point",
                category: "power",
                component: None,
                issue: format!("Power rail '{name}' has no test point"),
                recommendation: format!("Add a test point on '{name}' for debugging"),
            });
        }
    }

    findings
        .into_iter()
        .enumerate()
        .map(|(sheet, findings)| {
            let names: Vec<&String> = rails
                .iter()
                .filter(|rail| rail.sheets.contains(&sheet))
                .map(|rail| &rail.name)
                .collect();
            json!({
                "audit": "power_rails",
                "power_nets": names,
                "findings": findings,
                "summary": format!(
                    "{} power rail issues found across {} rails.",
                    findings.len(),
                    names.len()
                )
            })
        })
        .collect()
}

// ─── Manufacturing audit ─────────────────────────────────────────────────────

async fn handle_audit_manufacturing(
    args: &serde_json::Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board_path = get_path(args, "board")?;
    let fab_house = args["fab_house"].as_str().unwrap_or("jlcpcb");
    info!(board = %board_path.display(), fab_house = %fab_house, "[BETA] Running DFM audit");

    let content = tokio::fs::read_to_string(&board_path).await?;
    let tree = parse_sexp(&content)?;

    let mut findings = Vec::new();

    // Get fab constraints for the target fab house
    let (min_trace, _min_space, _min_drill, _min_annular) = match fab_house {
        "jlcpcb" => (0.127, 0.127, 0.3, 0.13), // JLCPCB standard capability
        "pcbway" => (0.1, 0.1, 0.2, 0.1),
        "oshpark" => (0.152, 0.152, 0.254, 0.127), // 6mil/6mil
        _ => (0.15, 0.15, 0.3, 0.13),
    };

    // Check board outline exists
    let has_edge_cuts = content.contains("Edge.Cuts");
    if !has_edge_cuts {
        findings.push(AuditFinding {
            severity: "error",
            rule: "no_board_outline",
            category: "dfm",
            component: None,
            issue: "No board outline found (Edge.Cuts layer is empty)".to_string(),
            recommendation: "Add a board outline on the Edge.Cuts layer using add_board_outline"
                .to_string(),
        });
    }

    // Check for footprints on both sides (assembly complexity)
    let fps = tree.find_all("footprint");
    let mut front_count = 0;
    let mut back_count = 0;
    for fp in &fps {
        if let Some(layer) = fp
            .find("layer")
            .and_then(|l| l.get(1))
            .and_then(|l| l.as_str())
        {
            if layer == "F.Cu" {
                front_count += 1;
            }
            if layer == "B.Cu" {
                back_count += 1;
            }
        }
    }
    if back_count > 0 && front_count > 0 {
        findings.push(AuditFinding {
            severity: "info",
            rule: "dual_side_assembly",
            category: "dfm",
            component: None,
            issue: format!(
                "Components on both sides: {} front, {} back. This requires dual-side assembly.",
                front_count, back_count
            ),
            recommendation: "Verify your fab house supports dual-side assembly. JLCPCB charges extra for back-side SMT.".to_string(),
        });
    }

    // Check for silkscreen overlapping pads
    let silkscreen_issues = check_silkscreen_overlap(&content, &tree);
    findings.extend(silkscreen_issues);

    // Check design rules in setup section
    let _setup = tree.find("setup");
    if let Some(_setup) = _setup {
        // Check trace width
        if let Some(trace_min) = find_design_rule_value(&content, "min_trace_width") {
            if trace_min < min_trace {
                findings.push(AuditFinding {
                    severity: "error",
                    rule: "trace_width_below_fab_minimum",
                    category: "dfm",
                    component: None,
                    issue: format!(
                        "Minimum trace width ({:.3}mm) is below {} capability ({:.3}mm)",
                        trace_min, fab_house, min_trace
                    ),
                    recommendation: format!(
                        "Increase minimum trace width to at least {:.3}mm",
                        min_trace
                    ),
                });
            }
        }
    }

    Ok(CallToolResult::text(
        serde_json::to_string(&json!({
            "audit": "manufacturing",
            "fab_house": fab_house,
            "components": { "front": front_count, "back": back_count },
            "findings": findings,
            "summary": format!("{} DFM issues found for {}.", findings.len(), fab_house)
        }))
        .unwrap(),
    ))
}

// ─── Unified design review ───────────────────────────────────────────────────

#[derive(Default)]
struct SchematicReviewCoverage {
    sheet_instances: usize,
    schematic_files: usize,
    symbol_instances: usize,
    resolved_symbols: usize,
    unresolved_symbols: usize,
    named_nets: usize,
    multi_unit_symbols: usize,
}

#[derive(Default)]
struct BoardReviewCoverage {
    footprints: usize,
    pads: usize,
    named_nets: usize,
}

struct AuditAggregate {
    name: &'static str,
    requested: usize,
    completed: usize,
    failed: usize,
    findings: Vec<Value>,
    /// Multi-function pins the connection audit judged to be data lines.
    not_treated_as_reset: u64,
}

impl AuditAggregate {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            requested: 0,
            completed: 0,
            failed: 0,
            findings: Vec::new(),
            not_treated_as_reset: 0,
        }
    }

    fn record(
        &mut self,
        source: &Path,
        result: anyhow::Result<CallToolResult>,
        diagnostics: &mut Vec<Value>,
    ) {
        self.requested += 1;
        if let Ok(result) = &result {
            self.not_treated_as_reset += result_count(result, "pins_not_treated_as_reset");
        }
        match result {
            Ok(result) => match extract_findings(&result) {
                Ok(findings) => {
                    self.completed += 1;
                    self.findings
                        .extend(findings.into_iter().map(|mut finding| {
                            finding["audit"] = json!(self.name);
                            finding["source"] = json!(source.display().to_string());
                            finding
                        }));
                }
                Err(reason) => {
                    self.failed += 1;
                    diagnostics.push(json!({
                        "code": "invalid_audit_result",
                        "audit": self.name,
                        "source": source.display().to_string(),
                        "message": reason
                    }));
                }
            },
            Err(error) => {
                self.failed += 1;
                diagnostics.push(json!({
                    "code": "audit_failed",
                    "audit": self.name,
                    "source": source.display().to_string(),
                    "message": error.to_string()
                }));
            }
        }
    }

    fn status(&self) -> &'static str {
        if self.failed == 0 {
            "complete"
        } else if self.completed > 0 {
            "partial"
        } else {
            "failed"
        }
    }

    fn summary(&self) -> Value {
        let mut summary = json!({
            "status": self.status(),
            "requested": self.requested,
            "completed": self.completed,
            "failed": self.failed,
            "findings": self.findings.len()
        });
        if self.not_treated_as_reset > 0 {
            summary["pins_not_treated_as_reset"] = json!(self.not_treated_as_reset);
        }
        summary
    }
}

#[derive(Default)]
pub(crate) struct SchematicHierarchyTraversal {
    pub(crate) sheet_instances: usize,
    pub(crate) schematic_files: Vec<PathBuf>,
    pub(crate) auditable_instances: Vec<SchematicSheetInstance>,
    pub(crate) diagnostics: Vec<Value>,
    seen_files: HashSet<PathBuf>,
}

fn collect_hierarchy(
    path: &Path,
    instance_path: &str,
    node: &Value,
    traversal: &mut SchematicHierarchyTraversal,
) {
    traversal.sheet_instances += 1;
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if traversal.seen_files.insert(canonical) {
        traversal.schematic_files.push(path.to_path_buf());
    }

    let hierarchy_error = node.get("error").and_then(Value::as_str);
    if let Some(error) = hierarchy_error {
        traversal.diagnostics.push(json!({
            "code": "hierarchy_error",
            "source": path.display().to_string(),
            "sheet_instance_path": instance_path,
            "message": error
        }));
    } else {
        traversal.auditable_instances.push(SchematicSheetInstance {
            path: path.to_path_buf(),
            instance_path: instance_path.to_string(),
        });
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for (index, child) in children.iter().enumerate() {
            let Some(file) = child.get("file").and_then(Value::as_str) else {
                traversal.diagnostics.push(json!({
                    "code": "hierarchy_error",
                    "source": path.display().to_string(),
                    "sheet_instance_path": instance_path,
                    "message": "hierarchy entry has no child file"
                }));
                continue;
            };
            let child_uuid = child
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    traversal.diagnostics.push(json!({
                        "code": "hierarchy_error",
                        "source": path.display().to_string(),
                        "sheet_instance_path": instance_path,
                        "message": "hierarchy entry has no sheet UUID"
                    }));
                    format!("unknown-{index}")
                });
            collect_hierarchy(
                &parent.join(file),
                &format!("{instance_path}{child_uuid}/"),
                child,
                traversal,
            );
        }
    }
}

pub(crate) fn inspect_hierarchy(root_path: &Path) -> anyhow::Result<SchematicHierarchyTraversal> {
    let project_name = project_name_for(root_path);
    let mut hierarchy_visited = HashSet::new();
    let hierarchy =
        sch_hierarchy::build_hierarchy_node(root_path, &project_name, 0, &mut hierarchy_visited)?;
    let mut traversal = SchematicHierarchyTraversal::default();
    collect_hierarchy(root_path, "/", &hierarchy, &mut traversal);
    Ok(traversal)
}

fn inspect_schematic_coverage(
    path: &Path,
    coverage: &mut SchematicReviewCoverage,
    diagnostics: &mut Vec<Value>,
) {
    let (_, tree) = match read_schematic(path) {
        Ok(loaded) => loaded,
        Err(error) => {
            diagnostics.push(json!({
                "code": "schematic_parse_failed",
                "source": path.display().to_string(),
                "message": error.to_string()
            }));
            return;
        }
    };

    let instances = extract_symbol_instances(&tree);
    let lib_syms = tree
        .find("lib_symbols")
        .map(|node| node.find_all("symbol"))
        .unwrap_or_default();
    coverage.symbol_instances += instances.len();
    coverage.named_nets += extract_all_net_labels(&tree)
        .into_iter()
        .map(|label| label.net)
        .collect::<HashSet<_>>()
        .len();

    let mut multi_unit_references = HashSet::new();
    for instance in &instances {
        let Some(lib_symbol) = find_lib_symbol(&lib_syms, instance) else {
            coverage.unresolved_symbols += 1;
            diagnostics.push(json!({
                "code": "unresolved_library_symbol",
                "source": path.display().to_string(),
                "reference": instance.reference,
                "library_symbol": instance.lib_symbol_name(),
                "message": "symbol was skipped by one or more design-review audits"
            }));
            continue;
        };
        coverage.resolved_symbols += 1;

        // A count, not a diagnostic: the audits select the placed unit's own
        // pins, so a multi-unit component is reviewed like any other. It stays
        // in coverage because "which parts here have several units" is what a
        // reader checks this number against.
        if extract_lib_pins(lib_symbol).len()
            > extract_lib_pins_for_unit(lib_symbol, instance.unit).len()
            && multi_unit_references.insert(instance.reference.clone())
        {
            coverage.multi_unit_symbols += 1;
        }
    }
}

fn inspect_board_coverage(path: &Path) -> anyhow::Result<BoardReviewCoverage> {
    let content = std::fs::read_to_string(path)?;
    let tree = parse_sexp(&content)?;
    Ok(BoardReviewCoverage {
        footprints: konnect_sexp::board::footprints(&tree).len(),
        // Pads are nested inside each footprint, so asking the root for them
        // returned 0 for every board this review has ever run on (#246).
        pads: konnect_sexp::board::count_pads(&tree),
        named_nets: konnect_sexp::net::count_distinct_nets(&tree),
    })
}

pub(crate) fn requested_schematic_scope(args: &Value) -> Result<&'static str, CallToolResult> {
    match args.get("schematic_scope") {
        None | Some(Value::Null) => Ok("file"),
        Some(Value::String(scope)) if scope == "file" => Ok("file"),
        Some(Value::String(scope)) if scope == "hierarchy" => Ok("hierarchy"),
        Some(Value::String(_)) => Err(invalid_arg(
            "schematic_scope",
            "expected 'file' or 'hierarchy'",
        )),
        Some(_) => Err(invalid_arg("schematic_scope", "expected a string")),
    }
}

pub(crate) fn decorate_file_audit_result(body: &mut Value, symbol_instances: usize) {
    body["schematic_scope"] = json!("file");
    body["status"] = json!("complete");
    body["coverage"] = json!({
        "sheet_instances": 1,
        "audited_sheet_instances": 1,
        "schematic_files": 1,
        "symbol_instances": symbol_instances
    });
    body["diagnostics"] = json!([]);
}

fn sum_sheet_metric(sheet_results: &[Value], key: &str) -> u64 {
    sheet_results
        .iter()
        .filter_map(|result| result.get(key).and_then(Value::as_u64))
        .sum()
}

async fn handle_scoped_schematic_audit(
    audit: StandaloneSchematicAudit,
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let schematic_scope = match requested_schematic_scope(args) {
        Ok(scope) => scope,
        Err(error) => return Ok(error),
    };
    let root_path = get_path(args, "schematic")?;

    if schematic_scope == "file" {
        let design = DesignNets::load_file(&root_path)?;
        let mut body = audit
            .run(&design)
            .pop()
            .ok_or_else(|| anyhow::anyhow!("audit returned no result"))??;
        decorate_file_audit_result(&mut body, design.sheets[0].symbol_instances);
        return Ok(CallToolResult::text(serde_json::to_string(&body)?));
    }

    let traversal = inspect_hierarchy(&root_path)?;
    let sheet_instances = traversal.sheet_instances;
    let schematic_files = traversal.schematic_files.len();
    let every_sheet_found = traversal.diagnostics.is_empty();
    let mut diagnostics = traversal.diagnostics;
    let mut sheet_results = Vec::new();
    let mut findings = Vec::new();
    let mut symbol_instances = 0usize;

    let design = DesignNets::load(&traversal.auditable_instances, every_sheet_found);
    let audit_failure = |sheet: &SchematicSheetInstance, error: &anyhow::Error| {
        json!({
            "code": "audit_failed",
            "audit": audit.name(),
            "source": sheet.path.display().to_string(),
            "sheet_instance_path": sheet.instance_path,
            "message": error.to_string()
        })
    };
    for (sheet, error) in &design.unread {
        diagnostics.push(audit_failure(sheet, error));
    }
    for (sheet, result) in design.sheets.iter().zip(audit.run(&design)) {
        let instance = &sheet.instance;
        let mut body = match result {
            Ok(body) => body,
            Err(error) => {
                diagnostics.push(audit_failure(instance, &error));
                continue;
            }
        };
        symbol_instances += sheet.symbol_instances;
        decorate_file_audit_result(&mut body, sheet.symbol_instances);
        body["source"] = json!(instance.path.display().to_string());
        body["sheet_instance_path"] = json!(instance.instance_path);
        if let Some(sheet_findings) = body.get_mut("findings").and_then(Value::as_array_mut) {
            for finding in sheet_findings {
                finding["source"] = json!(instance.path.display().to_string());
                finding["sheet_instance_path"] = json!(instance.instance_path);
                findings.push(finding.clone());
            }
        }
        sheet_results.push(body);
    }

    let status = if sheet_results.is_empty() {
        "failed"
    } else if diagnostics.is_empty() {
        "complete"
    } else {
        "partial"
    };
    let audited_sheet_instances = sheet_results.len();
    let finding_count = findings.len();
    let mut body = json!({
        "audit": audit.name(),
        "schematic_scope": "hierarchy",
        "status": status,
        "coverage": {
            "sheet_instances": sheet_instances,
            "audited_sheet_instances": audited_sheet_instances,
            "schematic_files": schematic_files,
            "symbol_instances": symbol_instances
        },
        "findings": findings,
        "sheet_results": sheet_results.clone(),
        "diagnostics": diagnostics,
        "summary": format!(
            "{} audit covered {}/{} sheet instances across {} schematic files; {} findings.",
            audit.name(),
            audited_sheet_instances,
            sheet_instances,
            schematic_files,
            finding_count
        )
    });

    match audit {
        StandaloneSchematicAudit::Decoupling => {
            // Preserve the pre-existing field that distinguishes connectivity
            // review from a physical PCB-distance check. `schematic_scope` is
            // the new file-versus-hierarchy contract.
            body["scope"] = json!("schematic_connectivity");
            body["pcb_distance_checked"] = json!(false);
            body["pass_count"] = json!(sum_sheet_metric(&sheet_results, "pass_count"));
            body["total_power_pins"] = json!(sum_sheet_metric(&sheet_results, "total_power_pins"));
        }
        StandaloneSchematicAudit::Connections => {
            body["pins_not_treated_as_reset"] = json!(sheet_results
                .iter()
                .filter_map(|result| result["pins_not_treated_as_reset"].as_array())
                .flatten()
                .collect::<Vec<_>>());
        }
        StandaloneSchematicAudit::PowerRails => {
            let rails = power_rails(&design);
            body["power_nets"] = json!(rails.iter().map(|rail| &rail.name).collect::<Vec<_>>());
            body["rails"] = json!(rails
                .iter()
                .map(|rail| json!({
                    "net": rail.name,
                    "names": rail.names,
                    "sheet_instance_paths": rail
                        .sheets
                        .iter()
                        .map(|sheet| &design.sheets[*sheet].instance.instance_path)
                        .collect::<Vec<_>>(),
                }))
                .collect::<Vec<_>>());
        }
        StandaloneSchematicAudit::BomHealth => {
            for key in [
                "total_components",
                "missing_mpn",
                "missing_footprint",
                "missing_value",
            ] {
                body[key] = json!(sum_sheet_metric(&sheet_results, key));
            }
        }
    }

    Ok(CallToolResult::text(serde_json::to_string(&body)?))
}

async fn handle_run_design_review(
    args: &serde_json::Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    info!("[BETA] Running full design review");
    let severity_filter = args["severity_filter"].as_str().unwrap_or("warning");
    let min_rank = match severity_filter {
        "error" => 2,
        "warning" => 1,
        _ => 0,
    };

    let offset = match opt_u32(args, "offset") {
        Ok(offset) => offset.unwrap_or(0) as usize,
        Err(error) => return Ok(error),
    };
    let limit = match opt_u32(args, "limit") {
        Ok(Some(0)) => return Ok(invalid_arg("limit", "must be at least 1")),
        Ok(limit) => limit.map(|limit| limit as usize),
        Err(error) => return Ok(error),
    };
    let output = match args.get("output") {
        None | Some(Value::Null) => None,
        Some(Value::String(output)) if !output.trim().is_empty() => Some(output.as_str()),
        Some(_) => return Ok(invalid_arg("output", "expected a non-empty file path")),
    };

    let root_path = get_path(args, "schematic")?;
    let traversal = inspect_hierarchy(&root_path)?;
    if let Some(reason) = output.and_then(|output| unusable_report_path(Path::new(output))) {
        return Ok(invalid_arg("output", reason));
    }
    let every_sheet_found = traversal.diagnostics.is_empty();
    let mut diagnostics = traversal.diagnostics;
    let mut schematic_coverage = SchematicReviewCoverage {
        sheet_instances: traversal.sheet_instances,
        schematic_files: traversal.schematic_files.len(),
        ..SchematicReviewCoverage::default()
    };
    for sheet in &traversal.auditable_instances {
        // A reused child file represents a distinct KiCad sheet instance each
        // time it appears. Count its symbols and named nets once per instance,
        // while the file-level audit calls below remain deduplicated.
        inspect_schematic_coverage(&sheet.path, &mut schematic_coverage, &mut diagnostics);
    }

    // Every audit sees the nets of the whole hierarchy. The work is still
    // recorded once per file: a sheet used twice repeats the same findings.
    let design = DesignNets::load(&traversal.auditable_instances, every_sheet_found);
    let mut audits = Vec::new();
    for audit in [
        StandaloneSchematicAudit::Decoupling,
        StandaloneSchematicAudit::Connections,
        StandaloneSchematicAudit::PowerRails,
        StandaloneSchematicAudit::BomHealth,
    ] {
        let mut aggregate = AuditAggregate::new(audit.name());
        let mut results: Vec<(&Path, anyhow::Result<Value>)> = design
            .sheets
            .iter()
            .map(|sheet| sheet.instance.path.as_path())
            .zip(audit.run(&design))
            .collect();
        for file in &traversal.schematic_files {
            let canonical = file.canonicalize().ok();
            let (of_file, rest) = results.into_iter().partition(|(path, _)| {
                path == file || (canonical.is_some() && path.canonicalize().ok() == canonical)
            });
            results = rest;
            aggregate.record(file, merge_instances(file, of_file), &mut diagnostics);
        }
        audits.push(aggregate);
    }

    if schematic_coverage.symbol_instances == 0 {
        diagnostics.push(json!({
            "code": "zero_symbol_instances",
            "source": root_path.display().to_string(),
            "message": "no symbol instances were found in the schematic hierarchy"
        }));
    }
    if schematic_coverage.named_nets == 0 {
        diagnostics.push(json!({
            "code": "zero_named_nets",
            "source": root_path.display().to_string(),
            "message": "no named nets were found in the schematic hierarchy"
        }));
    }

    let mut board_coverage = None;
    let mut drc_summary = None;
    if let Some(board) = args["board"].as_str() {
        let board_path = PathBuf::from(board);
        match inspect_board_coverage(&board_path) {
            Ok(coverage) => {
                if coverage.footprints == 0 {
                    diagnostics.push(json!({
                        "code": "zero_footprints",
                        "source": board_path.display().to_string(),
                        "message": "the supplied board contains no footprints"
                    }));
                } else if coverage.pads == 0 {
                    // A board with footprints and no pads is not a design, it
                    // is a failed read. #185 added the zero-footprint and
                    // zero-net diagnostics and missed this one, so an
                    // impossible pad count was absorbed into a "complete"
                    // review that then said LOOKS GOOD (#246).
                    diagnostics.push(json!({
                        "code": "zero_pads",
                        "source": board_path.display().to_string(),
                        "message": format!(
                            "the supplied board has {} footprints but no pads; \
                             the board was not read correctly, so this review \
                             cannot speak for it",
                            coverage.footprints
                        )
                    }));
                }
                board_coverage = Some(coverage);
            }
            Err(error) => diagnostics.push(json!({
                "code": "board_parse_failed",
                "source": board_path.display().to_string(),
                "message": error.to_string()
            })),
        }

        let mut manufacturing = AuditAggregate::new("manufacturing");
        let result = handle_audit_manufacturing(args, ctx).await;
        manufacturing.record(&board_path, result, &mut diagnostics);
        audits.push(manufacturing);

        // KiCad's own DRC is the authority on whether a board is clean, and
        // this review never asked it. It ran four schematic audits plus a DFM
        // check, found nothing, and said LOOKS GOOD about a board carrying 25
        // DRC errors and an unrouted net (#247). A review that has not
        // consulted DRC has not reviewed the board.
        match cli::run_drc(&ctx.config.kicad_cli, &board_path, false).await {
            Ok(report) => {
                for missing in report.missing_categories() {
                    // Parity is null for one of two reasons, and the fix is
                    // different: an older kicad-cli, or no schematic beside
                    // the board for it to compare against (#516).
                    let message = match (missing, &report.schematic_parity_diagnostic) {
                        ("schematic_parity", Some(reason)) => format!(
                            "schematic parity was not checked: {reason}; this review \
                             cannot speak to whether the board matches its schematic"
                        ),
                        _ => format!(
                            "kicad-cli did not report '{missing}', so this review \
                             cannot speak to that class of problem"
                        ),
                    };
                    diagnostics.push(json!({
                        "code": "drc_category_not_reported",
                        "source": board_path.display().to_string(),
                        "message": message
                    }));
                }
                drc_summary = Some(json!({
                    "errors": report.error_count(),
                    "design_rule_violations": report.violations.len(),
                    "unconnected_items": report.unconnected_items.as_ref().map(Vec::len),
                    "schematic_parity": report.schematic_parity.as_ref().map(Vec::len),
                }));
                let mut drc = AuditAggregate::new("drc");
                drc.requested += 1;
                drc.completed += 1;
                drc.findings.extend(report.all().map(|violation| {
                    json!({
                        "severity": violation.severity,
                        "category": "drc",
                        "rule": violation.rule,
                        "message": violation.description,
                        "location": violation.pos.as_ref().map(|p| json!({ "x": p.x, "y": p.y })),
                        "items": violation.items,
                    })
                }));
                audits.push(drc);
            }
            Err(error) => diagnostics.push(json!({
                "code": "drc_unavailable",
                "source": board_path.display().to_string(),
                "message": format!(
                    "DRC could not run, so no verdict here accounts for design \
                     rule violations or unrouted nets: {error:#}"
                )
            })),
        }
    }

    let audit_summaries = audits
        .iter()
        .map(|audit| (audit.name.to_string(), audit.summary()))
        .collect::<serde_json::Map<_, _>>();
    let completed_audits = audits.iter().map(|audit| audit.completed).sum::<usize>();
    let failed_audits = audits.iter().map(|audit| audit.failed).sum::<usize>();
    let mut all_findings = audits
        .iter()
        .flat_map(|audit| audit.findings.iter().cloned())
        .collect::<Vec<_>>();

    // Counted before the severity filter, like the three totals below it.
    let findings_by_rule = count_findings_by_rule(&audits);

    // Collect and filter findings
    let mut error_count = 0;
    let mut warning_count = 0;
    let mut info_count = 0;

    for finding in &all_findings {
        match finding["severity"].as_str().unwrap_or("info") {
            "error" => error_count += 1,
            "warning" => warning_count += 1,
            _ => info_count += 1,
        }
    }
    all_findings.retain(|finding| {
        let rank = match finding["severity"].as_str().unwrap_or("info") {
            "error" => 2,
            "warning" => 1,
            _ => 0,
        };
        rank >= min_rank
    });

    // Stable, so pages of one unchanged design line up with each other.
    // Sort by severity (errors first)
    all_findings.sort_by(|a, b| {
        let rank_a = match a["severity"].as_str().unwrap_or("") {
            "error" => 0,
            "warning" => 1,
            _ => 2,
        };
        let rank_b = match b["severity"].as_str().unwrap_or("") {
            "error" => 0,
            "warning" => 1,
            _ => 2,
        };
        rank_a.cmp(&rank_b)
    });

    let status = if completed_audits == 0 {
        "failed"
    } else if failed_audits > 0 || !diagnostics.is_empty() {
        "partial"
    } else {
        "complete"
    };
    let verdict = if status != "complete" {
        "INCOMPLETE — review could not evaluate the full design"
    } else if error_count > 0 {
        "NOT READY — critical issues must be fixed before manufacturing"
    } else if warning_count > 0 {
        "NEEDS ATTENTION — review warnings before manufacturing"
    } else {
        "LOOKS GOOD — no critical issues found"
    };

    let requested_audits = audits.iter().map(|audit| audit.requested).sum::<usize>();
    let retry = if status == "complete" {
        None
    } else {
        Some(json!({
            "safe": true,
            "scope": "failed_checks",
            "instruction": "rerun only the unavailable or failed checks after resolving their diagnostics"
        }))
    };
    let outcome_status = match status {
        "complete" => crate::outcome::OutcomeStatus::Complete,
        "partial" => crate::outcome::OutcomeStatus::Partial,
        _ => crate::outcome::OutcomeStatus::Failed,
    };
    let mut outcome = crate::outcome::summary(
        outcome_status,
        root_path.display().to_string(),
        "saved_schematic_hierarchy_and_optional_saved_board",
        requested_audits,
        completed_audits,
        failed_audits,
        retry,
    );
    outcome["diagnostic_count"] = json!(diagnostics.len());

    let mut body = json!({
        "design_review": {
            "status": status,
            "verdict": verdict,
            "errors": error_count,
            "warnings": warning_count,
            "info": info_count,
            "findings_by_rule": findings_by_rule,
            "severity_filter": severity_filter,
            "audits": audit_summaries,
            "coverage": {
                "schematic": {
                    "sheet_instances": schematic_coverage.sheet_instances,
                    "schematic_files": schematic_coverage.schematic_files,
                    "symbol_instances": schematic_coverage.symbol_instances,
                    "resolved_symbols": schematic_coverage.resolved_symbols,
                    "unresolved_symbols": schematic_coverage.unresolved_symbols,
                    "named_nets": schematic_coverage.named_nets,
                    "multi_unit_symbols": schematic_coverage.multi_unit_symbols
                },
                "board": board_coverage.map(|coverage| json!({
                    "footprints": coverage.footprints,
                    "pads": coverage.pads,
                    "named_nets": coverage.named_nets
                }))
            },
            // Null when no board was supplied, or when DRC could not run
            // — in the latter case `diagnostics` says so and the verdict
            // is INCOMPLETE. Never zero: this review must not be able to
            // imply a clean board it did not check.
            "drc": drc_summary,
            "diagnostics": diagnostics
        },
        "outcome": outcome
    });

    if let Some(output) = output {
        let mut report = body.clone();
        report["design_review"]["findings"] = json!(all_findings);
        // The review is done either way, so a report that cannot be written is
        // stated beside it rather than replacing it.
        body["design_review"]["report_file"] =
            match super::drc::write_report(output, &serde_json::to_string_pretty(&report)?).await {
                Ok(()) => json!({
                    "path": output,
                    "written": true,
                    "findings": all_findings.len()
                }),
                Err(error) => json!({
                    "path": output,
                    "written": false,
                    "error": format!("{error:#}")
                }),
            };
    }

    attach_findings_page(&mut body, &all_findings, offset, limit)?;
    Ok(CallToolResult::text(serde_json::to_string(&body)?))
}

/// The size `run_design_review` keeps its response to, in characters.
///
/// A 28-sheet design produced 124,119 characters, which its client refused
/// outright, so no finding was visible at all. The tool description states this
/// number; change both together.
const MAX_REVIEW_RESPONSE_CHARS: usize = 20_000;

/// Room the findings keep when the parts that are never shortened, the
/// diagnostics above all, use up [`MAX_REVIEW_RESPONSE_CHARS`] by themselves.
const MIN_FINDINGS_CHARS: usize = 4_000;

/// Add the findings from `offset` that fit, and the account of those that do
/// not. Everything already in `body` stays whole.
///
/// At least one finding is returned whenever one is left, even if it is larger
/// than its room: a page that returned none would have no next offset.
fn attach_findings_page(
    body: &mut Value,
    findings: &[Value],
    offset: usize,
    limit: Option<usize>,
) -> anyhow::Result<()> {
    let total = findings.len();
    let page = |returned: usize| {
        let next = offset.saturating_add(returned);
        let omitted = total - returned;
        json!({
            "offset": offset,
            "returned": returned,
            "total": total,
            "omitted": omitted,
            "next_offset": (next < total).then_some(next),
            "note": (omitted > 0).then(|| format!(
                "{omitted} of {total} findings at or above severity_filter are not in this \
                 response. Pass offset to page through them, or output to write them all to a file."
            )),
        })
    };

    // Measured with every number of the page account at its widest.
    body["design_review"]["findings"] = json!([]);
    body["design_review"]["findings_page"] = page(0);
    let fixed = serde_json::to_string(body)?.chars().count() + total.to_string().len() * 2;
    let room = MAX_REVIEW_RESPONSE_CHARS
        .saturating_sub(fixed)
        .max(MIN_FINDINGS_CHARS);

    let mut used = 0;
    let mut shown = Vec::new();
    for finding in findings
        .iter()
        .skip(offset)
        .take(limit.unwrap_or(usize::MAX))
    {
        let size = serde_json::to_string(finding)?.chars().count() + 1;
        if !shown.is_empty() && used + size > room {
            break;
        }
        used += size;
        shown.push(finding);
    }
    body["design_review"]["findings_page"] = page(shown.len());
    body["design_review"]["findings"] = json!(shown);
    Ok(())
}

/// One file's result, from the results of every place the file is used.
///
/// Two uses of a sheet usually have the same faults, so a repeated finding is
/// listed once and `sheet_instances` says how often it was made.
fn merge_instances(
    file: &Path,
    results: Vec<(&Path, anyhow::Result<Value>)>,
) -> anyhow::Result<CallToolResult> {
    if results.is_empty() {
        read_schematic(file)?;
        anyhow::bail!("the sheet was not audited");
    }
    let mut findings: Vec<Value> = Vec::new();
    let mut not_treated_as_reset = Vec::new();
    for (ordinal, (_, body)) in results.into_iter().enumerate() {
        let mut body = body?;
        for mut finding in body["findings"]
            .as_array_mut()
            .into_iter()
            .flat_map(std::mem::take)
        {
            let same = |held: &&mut Value| {
                ["severity", "rule", "component", "issue"]
                    .iter()
                    .all(|key| held[*key] == finding[*key])
            };
            // Only against earlier uses: one use repeating itself is two pins.
            match findings
                .iter_mut()
                .filter(|held| held["last_use"] != json!(ordinal))
                .find(same)
            {
                Some(held) => {
                    held["last_use"] = json!(ordinal);
                    held["sheet_instances"] =
                        json!(held["sheet_instances"].as_u64().unwrap_or(1) + 1);
                }
                None => {
                    finding["last_use"] = json!(ordinal);
                    findings.push(finding);
                }
            }
        }
        for pin in body["pins_not_treated_as_reset"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if !not_treated_as_reset.contains(pin) {
                not_treated_as_reset.push(pin.clone());
            }
        }
    }
    for finding in &mut findings {
        finding
            .as_object_mut()
            .map(|finding| finding.remove("last_use"));
    }
    Ok(CallToolResult::json(&json!({
        "findings": findings,
        "pins_not_treated_as_reset": not_treated_as_reset.len()
    })))
}

/// How many findings each rule produced, most serious and most frequent first.
fn count_findings_by_rule(audits: &[AuditAggregate]) -> Vec<Value> {
    let mut counts: BTreeMap<(u8, &str, &str, &str), usize> = BTreeMap::new();
    for audit in audits {
        for finding in &audit.findings {
            let severity = finding["severity"].as_str().unwrap_or("info");
            let rank = match severity {
                "error" => 0,
                "warning" => 1,
                _ => 2,
            };
            let rule = finding["rule"].as_str().unwrap_or("unspecified");
            *counts
                .entry((rank, audit.name, rule, severity))
                .or_default() += 1;
        }
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by_key(|((rank, ..), count)| (*rank, std::cmp::Reverse(*count)));
    counts
        .into_iter()
        .map(|((_, audit, rule, severity), count)| {
            json!({ "audit": audit, "rule": rule, "severity": severity, "count": count })
        })
        .collect()
}

/// Why a report must not be written to `output`, checked before any audit runs.
/// The write replaces its destination, so a design file is never one.
fn unusable_report_path(output: &Path) -> Option<&'static str> {
    // Through a link too: the name alone does not say what would be replaced.
    let target = output
        .canonicalize()
        .unwrap_or_else(|_| output.to_path_buf());
    let is_design_file = target.extension().is_some_and(|extension| {
        extension
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with("kicad_")
    });
    if is_design_file {
        Some("must not be a KiCAD design file")
    } else if output.is_dir() {
        Some("is a directory")
    } else if output.ancestors().skip(1).any(Path::is_file) {
        Some("has a parent that is a file, not a directory")
    } else {
        None
    }
}

// ─── BOM health check ───────────────────────────────────────────────────────

fn check_file_bom_health(sch_path: &Path) -> anyhow::Result<Value> {
    info!(schematic = %sch_path.display(), "[BETA] Running BOM health check");

    let sch = cse::Schematic::load(sch_path)
        .map_err(|e| anyhow::anyhow!("Failed to load schematic: {e}"))?;

    let mut findings = Vec::new();
    let mut total_components = 0;
    let mut missing_mpn = 0;
    let mut missing_footprint = 0;
    let mut missing_value = 0;

    for sym in sch.symbols.iter() {
        let reference = match sym.reference() {
            Some(r) => r,
            None => continue,
        };

        if crate::tools::is_power_symbol_reference(reference) {
            continue;
        }
        total_components += 1;

        let value = sym.value_str().unwrap_or("");

        // Check for missing value
        if value.is_empty() || value == "~" {
            missing_value += 1;
            findings.push(AuditFinding {
                severity: "warning",
                rule: "missing_value",
                category: "bom",
                component: Some(reference.to_owned()),
                issue: format!("{} has no value assigned", reference),
                recommendation: "Set the component value (e.g., '100nF', '10k', 'STM32F411')"
                    .to_string(),
            });
        }

        // Check for missing footprint
        let footprint = sym.footprint().unwrap_or("");
        if footprint.is_empty() || footprint == "~" {
            missing_footprint += 1;
            findings.push(AuditFinding {
                severity: "error",
                rule: "missing_footprint",
                category: "bom",
                component: Some(reference.to_owned()),
                issue: format!("{} ({}) has no footprint assigned", reference, value),
                recommendation: "Assign a footprint before PCB layout".to_string(),
            });
        }

        // Check for missing MPN (per-component check via properties)
        let has_mpn = sym.property("MPN").is_some() || sym.property("LCSC").is_some();
        if reference.starts_with('U') && !has_mpn {
            missing_mpn += 1;
            findings.push(AuditFinding {
                severity: "warning",
                rule: "missing_mpn",
                category: "bom",
                component: Some(reference.to_owned()),
                issue: format!(
                    "{} ({}) has no MPN (Manufacturer Part Number)",
                    reference, value
                ),
                recommendation:
                    "Add an MPN property for accurate BOM generation and supply chain lookup"
                        .to_string(),
            });
        }
    }

    Ok(json!({
        "audit": "bom_health",
        "total_components": total_components,
        "missing_mpn": missing_mpn,
        "missing_footprint": missing_footprint,
        "missing_value": missing_value,
        "findings": findings,
        "summary": format!(
            "{} components, {} issues. {} missing footprints, {} missing values.",
            total_components, findings.len(), missing_footprint, missing_value
        )
    }))
}

// ─── Helper functions ────────────────────────────────────────────────────────

fn is_power_pin_name(name: &str) -> bool {
    let upper = name.to_uppercase();
    upper.starts_with("VCC")
        || upper.starts_with("VDD")
        || upper.starts_with("VBUS")
        || upper.starts_with("V+")
        || upper.starts_with("VIN")
        || upper.starts_with("3V3")
        || upper.starts_with("5V")
        || upper.starts_with("1V")
        || upper.starts_with("2V")
        || upper == "AVCC"
        || upper == "AVDD"
        || upper == "DVCC"
        || upper == "DVDD"
        || upper.starts_with("VCAP")
        || upper.starts_with("VREF")
        || upper.contains("POWER")
        || upper.contains("PWR")
}

fn has_i2c_pins(pins: &[DesignPin]) -> bool {
    let has = |needle: &str| {
        pins.iter()
            .any(|held| held.pin.name.to_uppercase().contains(needle))
    };
    has("SDA") && has("SCL")
}

/// `C1` is a capacitor, `CN1` is a connector.
fn is_capacitor(inst: &SymbolInstance) -> bool {
    inst.reference.starts_with('C') && !inst.reference.starts_with("CN")
}

/// Whether a capacitor's value reads as bulk capacitance (>= 10uF).
///
/// The `10µ`/`22µ`/`47µ` arms never match — `to_uppercase` maps U+00B5 MICRO
/// SIGN to Greek `Μ`. Left as found: that is a value-parsing bug, not a
/// net-resolution one.
fn is_bulk_capacitor_value(value: &str) -> bool {
    let upper = value.to_uppercase();
    upper.contains("10U")
        || upper.contains("22U")
        || upper.contains("47U")
        || upper.contains("100U")
        || upper.contains("220U")
        || upper.contains("470U")
        || upper.contains("1000U")
        || upper.contains("10µ")
        || upper.contains("22µ")
        || upper.contains("47µ")
}

/// A capacitance written the way schematics write it, in nF: `100nF`, `0.1u`,
/// `4u7`, `10uF 25V`, `100n/50V`.
///
/// A bare number is refused. `104` is 100nF as a printed code and 104pF by
/// another habit, and a guess here would hide or invent a finding.
fn capacitance_nf(value: &str) -> Option<f64> {
    let value = value.trim().replace(',', ".");
    let digits = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let (number, rest) = value.split_at(digits);
    let rest = rest.trim_start();
    let unit = rest.chars().next()?;
    let to_nf = match unit {
        'p' | 'P' => 1e-3,
        'n' | 'N' => 1.0,
        // Both code points for micro are in use.
        'u' | 'U' | '\u{b5}' | '\u{3bc}' => 1e3,
        'm' => 1e6,
        'F' => 1e9,
        _ => return None,
    };
    let mut rest = &rest[unit.len_utf8()..];
    let mut number = number.to_string();
    // `4u7`: the unit stands where the decimal point would.
    let decimals = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    if decimals > 0 {
        if number.contains('.') {
            return None;
        }
        number = format!("{number}.{}", &rest[..decimals]);
        rest = &rest[decimals..];
    }
    if unit != 'F' {
        rest = rest.strip_prefix(['f', 'F']).unwrap_or(rest);
    }
    if rest.starts_with(|c: char| c.is_alphanumeric()) {
        return None;
    }
    // Rounded, so that 0.1uF is 100nF and not a hair less.
    let nf = number.parse::<f64>().ok()? * to_nf;
    Some((nf * 1e6).round() / 1e6)
}

/// A capacitor with a pin on a net.
struct NetCapacitor {
    sheet: usize,
    reference: String,
    value: String,
    nf: Option<f64>,
}

/// The capacitors found on a net, added up.
#[derive(Default)]
struct Capacitance {
    total_nf: f64,
    largest_nf: f64,
    /// How many values [`capacitance_nf`] could not read.
    unreadable: usize,
    parts: Vec<Value>,
}

impl Capacitance {
    fn of<'a>(capacitors: impl Iterator<Item = &'a NetCapacitor>) -> Self {
        let mut sum = Capacitance::default();
        for NetCapacitor {
            reference,
            value,
            nf,
            ..
        } in capacitors
        {
            match nf {
                Some(nf) => {
                    sum.total_nf += nf;
                    sum.largest_nf = sum.largest_nf.max(*nf);
                }
                None => sum.unreadable += 1,
            }
            sum.parts
                .push(json!({ "reference": reference, "value": value, "capacitance_nf": nf }));
        }
        sum.total_nf = (sum.total_nf * 1e6).round() / 1e6;
        sum
    }

    /// `10nF (C4)`, or the count when there are too many to list.
    fn describe(&self) -> String {
        let parts = match self.parts.len() {
            count @ 0..=4 => self.parts[..count]
                .iter()
                .filter_map(|part| part["reference"].as_str())
                .collect::<Vec<_>>()
                .join(", "),
            count => format!("{count} capacitors"),
        };
        if self.total_nf >= 1000.0 {
            format!("{}uF ({parts})", self.total_nf / 1000.0)
        } else {
            format!("{}nF ({parts})", self.total_nf)
        }
    }
}

/// What the audits ask of a net, collected in one pass over the design.
struct NetFacts {
    capacitors: HashMap<NetId, Vec<NetCapacitor>>,
    /// Nets with a capacitor that reads as bulk capacitance (>= 10uF).
    bulk: HashSet<NetId>,
    test_points: HashSet<NetId>,
    /// Nets a resistor ties to a power net, the power net itself included.
    pulled_up: HashSet<NetId>,
}

impl NetFacts {
    fn collect(design: &DesignNets) -> Self {
        let mut facts = NetFacts {
            capacitors: HashMap::new(),
            bulk: HashSet::new(),
            test_points: HashSet::new(),
            pulled_up: HashSet::new(),
        };
        for (sheet, unit) in design
            .sheets
            .iter()
            .enumerate()
            .flat_map(|(sheet, held)| held.units.iter().map(move |unit| (sheet, unit)))
        {
            let inst = &unit.instance;
            let nets: HashSet<NetId> = unit.pins.iter().map(|held| held.net).collect();
            if is_capacitor(inst) {
                if is_bulk_capacitor_value(&inst.value) {
                    facts.bulk.extend(&nets);
                }
                for net in &nets {
                    facts
                        .capacitors
                        .entry(*net)
                        .or_default()
                        .push(NetCapacitor {
                            sheet,
                            reference: inst.reference.clone(),
                            value: inst.value.clone(),
                            nf: capacitance_nf(&inst.value),
                        });
                }
            }
            if inst.reference.starts_with("TP") || inst.value.to_uppercase().contains("TESTPOINT") {
                facts.test_points.extend(&nets);
            }
            // Every name on the net, not the winning one: a rail KiCad calls
            // `SYS` because a global label outranks its `+3V3` symbol is still
            // the rail this resistor pulls to.
            if inst.reference.starts_with('R')
                && nets
                    .iter()
                    .any(|net| design.aliases(*net).any(is_power_net_name))
            {
                facts.pulled_up.extend(&nets);
            }
        }
        facts
    }

    /// The capacitors on `net`, on one sheet or on all of them.
    fn capacitance(&self, net: NetId, sheet: Option<usize>) -> Capacitance {
        Capacitance::of(
            self.on_net(net)
                .filter(|held| sheet.is_none_or(|sheet| held.sheet == sheet)),
        )
    }

    fn capacitance_elsewhere(&self, net: NetId, sheet: usize) -> Capacitance {
        Capacitance::of(self.on_net(net).filter(|held| held.sheet != sheet))
    }

    fn on_net(&self, net: NetId) -> impl Iterator<Item = &NetCapacitor> {
        self.capacitors.get(&net).into_iter().flatten()
    }
}

/// One rail of the design.
struct PowerRail {
    net: NetId,
    /// The name KiCad's precedence gives this net.
    name: String,
    /// Every name on it. The ground skips read all of them: a rail a power
    /// symbol calls `GND` and a global label calls `RETURN` is still ground,
    /// even though the global label wins the name.
    names: BTreeSet<String>,
    /// The sheets that draw it, in hierarchy order. Never empty.
    sheets: Vec<usize>,
}

impl PowerRail {
    fn any_name_contains(&self, needle: &str) -> bool {
        self.names
            .iter()
            .any(|name| name.to_uppercase().contains(needle))
    }
}

/// The power rails of the design: every net a power symbol names, plus every
/// label whose name reads like a rail.
///
/// `PWR_FLAG` is not a rail and does not appear: its pin is `power_out`, which
/// the label extractor skips.
///
/// One rail per *net*, not per name or per sheet. A rail named by both a `+3V3`
/// power symbol and a `VCC` label is one net that KiCad calls `+3V3`, and
/// listing it twice made every audit above report the name the capacitors did
/// not resolve to as a rail with nothing on it.
fn power_rails(design: &DesignNets) -> Vec<PowerRail> {
    let rail_nets: HashSet<NetId> = design
        .sheets
        .iter()
        .flat_map(|sheet| &sheet.labels)
        .filter(|(label, _)| label.kind == LabelKind::PowerSymbol || is_power_net_name(&label.net))
        .map(|(_, net)| *net)
        .collect();
    let mut rails: Vec<PowerRail> = rail_nets
        .into_iter()
        .map(|net| PowerRail {
            net,
            name: design.name(net).unwrap_or_default().to_string(),
            names: design.aliases(net).map(str::to_string).collect(),
            sheets: (0..design.sheets.len())
                .filter(|sheet| {
                    design.sheets[*sheet]
                        .labels
                        .iter()
                        .any(|(_, held)| *held == net)
                })
                .collect(),
        })
        .collect();
    rails.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.sheets.cmp(&b.sheets)));
    rails
}

fn is_power_net_name(name: &str) -> bool {
    let upper = name.to_uppercase();
    upper.starts_with("VCC")
        || upper.starts_with("VDD")
        || upper.starts_with("3V3")
        || upper.starts_with("5V")
        || upper.starts_with("12V")
        || upper.starts_with("VBUS")
        || upper == "GND"
        || upper == "DGND"
        || upper == "AGND"
        || upper.starts_with("+")
        || upper.starts_with("V+")
}

fn check_silkscreen_overlap(
    _content: &str,
    tree: &konnect_sexp::parser::SexpNode,
) -> Vec<AuditFinding> {
    // Simplified check: look for footprints that are very close together
    // A full implementation would check bounding boxes of silkscreen elements
    let fps = tree.find_all("footprint");
    let mut findings = Vec::new();

    let positions: Vec<(String, f64, f64)> = fps
        .iter()
        .filter_map(|fp| {
            let reference = fp
                .find_all("property")
                .iter()
                .find(|p| p.get(1).and_then(|n| n.as_str()) == Some("Reference"))
                .and_then(|p| p.get(2))
                .and_then(|n| n.as_str())?
                .to_string();
            let at = fp.find("at")?;
            let x = at.get_f64(1)?;
            let y = at.get_f64(2)?;
            Some((reference, x, y))
        })
        .collect();

    for i in 0..positions.len() {
        for j in (i + 1)..positions.len() {
            let (ref ref_a, xa, ya) = positions[i];
            let (ref ref_b, xb, yb) = positions[j];
            let dist = ((xa - xb).powi(2) + (ya - yb).powi(2)).sqrt();
            if dist < 1.0 {
                // Less than 1mm apart
                findings.push(AuditFinding {
                    severity: "warning",
                    rule: "footprints_too_close",
                    category: "dfm",
                    component: Some(format!("{}, {}", ref_a, ref_b)),
                    issue: format!(
                        "{} and {} are only {:.2}mm apart — possible silkscreen overlap or assembly issue",
                        ref_a, ref_b, dist
                    ),
                    recommendation: "Increase spacing between components to at least 1mm for reliable assembly".to_string(),
                });
            }
        }
    }
    findings
}

fn find_design_rule_value(content: &str, rule_name: &str) -> Option<f64> {
    let pat = format!("({} ", rule_name);
    let pos = content.find(&pat)?;
    let after = &content[pos + pat.len()..];
    let end = after.find(')')?;
    after[..end].trim().parse().ok()
}

/// A count in an audit's JSON result, 0 when it has none.
fn result_count(result: &CallToolResult, key: &str) -> u64 {
    let Some(crate::mcp::protocol::ToolContent::Text { text }) = result.content.first() else {
        return 0;
    };
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|body| body.get(key)?.as_u64())
        .unwrap_or(0)
}

fn extract_findings(result: &CallToolResult) -> Result<Vec<Value>, String> {
    let text = match result.content.first() {
        Some(crate::mcp::protocol::ToolContent::Text { text }) => text,
        Some(_) => return Err("audit returned non-text content".to_string()),
        None => return Err("audit returned no content".to_string()),
    };
    if result.is_error {
        return Err(format!("audit returned an error result: {text}"));
    }

    let parsed = serde_json::from_str::<Value>(text)
        .map_err(|error| format!("audit result was not valid JSON: {error}"))?;
    let findings = parsed
        .get("findings")
        .and_then(Value::as_array)
        .ok_or_else(|| "audit result did not contain a findings array".to_string())?;
    if findings.iter().any(|finding| !finding.is_object()) {
        return Err("audit findings must be JSON objects".to_string());
    }
    Ok(findings.clone())
}

/// A context with no `kicad_cli`, no board and no project — every field of
/// `ServerConfig` at its default. Both test modules below run tools that only
/// read a schematic off disk.
#[cfg(test)]
fn test_ctx() -> ToolContext {
    ToolContext::new(
        crate::tools::ServerConfig::default(),
        std::sync::Arc::new(crate::router::ToolRouter::new()),
    )
}

#[cfg(test)]
mod review_completion_tests {
    use super::*;
    use konnect_sexp::schematic::HierarchicalSheetSpec;
    use konnect_sexp::schematic::{format_blank_schematic, format_hierarchical_sheet};
    use tempfile::TempDir;

    fn single_unit_schematic(footprint: &str) -> String {
        format!(
            r#"(kicad_sch
  (version 20250610)
  (generator "konnect")
  (generator_version "10.0")
  (uuid "11111111-1111-4111-8111-111111111111")
  (paper "A4")
  (lib_symbols
    (symbol "Device:R"
      (property "Reference" "R" (at 0 0 0))
      (property "Value" "R" (at 0 0 0))
      (symbol "R_1_1"
        (pin passive line (at 0 0 0) (length 2.54) (name "~") (number "1"))
      )
    )
  )
  (label "SIG" (at 20 20 0) (uuid "22222222-2222-4222-8222-222222222222"))
  (symbol
    (lib_id "Device:R")
    (at 20 20 0)
    (unit 1)
    (in_bom yes)
    (on_board yes)
    (dnp no)
    (uuid "33333333-3333-4333-8333-333333333333")
    (property "Reference" "R1" (at 20 20 0))
    (property "Value" "10k" (at 20 20 0))
    (property "Footprint" "{footprint}" (at 20 20 0))
    (pin "1" (uuid "44444444-4444-4444-8444-444444444444"))
  )
)
"#
        )
    }

    fn multi_unit_schematic() -> String {
        r#"(kicad_sch
  (version 20250610)
  (generator "konnect")
  (generator_version "10.0")
  (uuid "11111111-1111-4111-8111-111111111111")
  (paper "A4")
  (lib_symbols
    (symbol "Logic:DUAL"
      (property "Reference" "U" (at 0 0 0))
      (property "Value" "DUAL" (at 0 0 0))
      (symbol "DUAL_1_1"
        (pin input line (at 0 0 0) (length 2.54) (name "A") (number "1"))
      )
      (symbol "DUAL_2_1"
        (pin output line (at 0 0 0) (length 2.54) (name "Y") (number "2"))
      )
    )
  )
  (label "SIG" (at 20 20 0) (uuid "22222222-2222-4222-8222-222222222222"))
  (symbol
    (lib_id "Logic:DUAL")
    (at 20 20 0)
    (unit 1)
    (in_bom yes)
    (on_board yes)
    (dnp no)
    (uuid "33333333-3333-4333-8333-333333333333")
    (property "Reference" "U1" (at 20 20 0))
    (property "Value" "DUAL" (at 20 20 0))
    (property "Footprint" "Package_DIP:DIP-8_W7.62mm" (at 20 20 0))
    (property "MPN" "TEST-DUAL" (at 20 20 0))
    (pin "1" (uuid "44444444-4444-4444-8444-444444444444"))
  )
)
"#
        .to_string()
    }

    fn unresolved_symbol_schematic() -> String {
        r#"(kicad_sch
  (version 20250610)
  (generator "konnect")
  (generator_version "10.0")
  (uuid "11111111-1111-4111-8111-111111111111")
  (paper "A4")
  (lib_symbols)
  (label "SIG" (at 20 20 0) (uuid "22222222-2222-4222-8222-222222222222"))
  (symbol
    (lib_id "Missing:Part")
    (at 20 20 0)
    (unit 1)
    (in_bom yes)
    (on_board yes)
    (dnp no)
    (uuid "33333333-3333-4333-8333-333333333333")
    (property "Reference" "R1" (at 20 20 0))
    (property "Value" "10k" (at 20 20 0))
    (property "Footprint" "Resistor_SMD:R_0603_1608Metric" (at 20 20 0))
  )
)
"#
        .to_string()
    }

    fn root_with_child(file: &str) -> String {
        let mut root = format_blank_schematic();
        let insert_at = root.rfind(')').expect("blank schematic has a root close");
        let block = format_hierarchical_sheet(HierarchicalSheetSpec {
            name: "Power",
            file,
            x: 20.0,
            y: 20.0,
            width: 80.0,
            height: 50.0,
            project_name: "root",
            parent_instance_path: "/11111111-1111-4111-8111-111111111111",
            page: "2",
        });
        root.insert_str(insert_at, &block);
        root
    }

    fn root_with_reused_child(file: &str) -> String {
        let mut root = root_with_child(file);
        let insert_at = root.rfind(')').expect("blank schematic has a root close");
        let block = format_hierarchical_sheet(HierarchicalSheetSpec {
            name: "Power B",
            file,
            x: 120.0,
            y: 20.0,
            width: 80.0,
            height: 50.0,
            project_name: "root",
            parent_instance_path: "/11111111-1111-4111-8111-111111111111",
            page: "3",
        });
        root.insert_str(insert_at, &block);
        root
    }

    fn tool_json(result: CallToolResult) -> Value {
        assert!(!result.is_error, "audit must return a structured result");
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("audit result must be text JSON")
        };
        serde_json::from_str(text).expect("audit result must be valid JSON")
    }

    fn review_json(result: CallToolResult) -> Value {
        assert!(
            !result.is_error,
            "incomplete review is a verdict, not a tool error"
        );
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("review result must be text JSON")
        };
        serde_json::from_str(text).expect("review result must be valid JSON")
    }

    async fn review(schematic: &Path, board: Option<&Path>) -> Value {
        let mut args = json!({"schematic": schematic.display().to_string()});
        if let Some(board) = board {
            args["board"] = json!(board.display().to_string());
        }
        review_json(handle_run_design_review(&args, &test_ctx()).await.unwrap())
    }

    #[test]
    fn audit_errors_and_shape_mismatches_are_not_empty_successes() {
        assert!(extract_findings(&CallToolResult::error("boom")).is_err());
        assert!(extract_findings(&CallToolResult::text("{}"))
            .unwrap_err()
            .contains("findings array"));
        assert!(
            extract_findings(&CallToolResult::text(r#"{"findings":["not an object"]}"#))
                .unwrap_err()
                .contains("JSON objects")
        );
    }

    /// `count` resistors with no footprint and no value: two findings each, the
    /// errors after the warnings in file order.
    fn faulty_schematic(count: usize) -> String {
        let body = single_unit_schematic("");
        let start = body.find("  (symbol\n    (lib_id").unwrap();
        let end = body.rfind(')').unwrap();
        let symbols: String = (1..=count)
            .map(|n| {
                body[start..end]
                    .replace("\"R1\"", &format!("\"R{n}\""))
                    .replace("\"10k\"", "\"\"")
                    .replace("33333333-3333-4333", &format!("{n:08}-3333-4333"))
            })
            .collect();
        format!("{}{symbols})\n", &body[..start])
    }

    async fn sized_review(args: Value) -> (usize, Value) {
        let result = handle_run_design_review(&args, &test_ctx()).await.unwrap();
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("review result must be text JSON")
        };
        (text.chars().count(), review_json(result))
    }

    /// 600 findings came back whole and the client refused the response, so
    /// nobody saw one. The parts that decide what to do next all stay.
    #[tokio::test]
    async fn a_large_review_fits_its_documented_size_and_says_what_it_left_out() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("large.kicad_sch");
        std::fs::write(&root, faulty_schematic(300)).unwrap();

        let (size, body) = sized_review(json!({ "schematic": root })).await;
        let report = &body["design_review"];
        assert!(size <= MAX_REVIEW_RESPONSE_CHARS, "{size} characters");
        assert!(
            size > MAX_REVIEW_RESPONSE_CHARS * 9 / 10,
            "{size} characters"
        );
        assert!(report["verdict"].as_str().unwrap().starts_with("NOT READY"));
        assert_eq!(report["errors"], 300);
        assert_eq!(report["warnings"], 300);
        assert_eq!(report["coverage"]["schematic"]["symbol_instances"], 300);
        assert_eq!(
            report["findings_by_rule"],
            json!([
                { "audit": "bom_health", "rule": "missing_footprint", "severity": "error", "count": 300 },
                { "audit": "bom_health", "rule": "missing_value", "severity": "warning", "count": 300 },
            ])
        );

        let shown = report["findings"].as_array().unwrap();
        assert!(!shown.is_empty());
        assert!(shown.iter().all(|finding| finding["severity"] == "error"));
        let page = &report["findings_page"];
        assert_eq!(page["total"], 600);
        assert_eq!(page["returned"], shown.len());
        assert_eq!(page["omitted"], 600 - shown.len());
        assert_eq!(page["next_offset"], shown.len());
        assert!(page["note"]
            .as_str()
            .unwrap()
            .contains("not in this response"));
    }

    #[tokio::test]
    async fn pages_cover_every_finding_once_and_each_fits() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("large.kicad_sch");
        std::fs::write(&root, faulty_schematic(150)).unwrap();

        let mut issues = Vec::new();
        let mut offset = json!(0);
        while !offset.is_null() {
            let (size, body) = sized_review(json!({ "schematic": root, "offset": offset })).await;
            assert!(size <= MAX_REVIEW_RESPONSE_CHARS, "{size} characters");
            let report = &body["design_review"];
            issues.extend(
                report["findings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|finding| finding["issue"].as_str().unwrap().to_string()),
            );
            offset = report["findings_page"]["next_offset"].clone();
        }
        assert_eq!(issues.len(), 300);
        assert_eq!(issues.iter().collect::<HashSet<_>>().len(), 300);

        let (_, body) = sized_review(json!({ "schematic": root, "limit": 3 })).await;
        assert_eq!(body["design_review"]["findings_page"]["returned"], 3);
        assert_eq!(body["design_review"]["findings_page"]["omitted"], 297);
    }

    /// The reasons for INCOMPLETE are the one part allowed past the limit.
    #[tokio::test]
    async fn incomplete_reasons_are_never_shortened() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("unresolved.kicad_sch");
        // No embedded symbols, so every part is a diagnostic of its own.
        let source = faulty_schematic(300);
        let start = source.find("  (lib_symbols").unwrap();
        let end = source.find("  (label").unwrap();
        std::fs::write(
            &root,
            format!("{}  (lib_symbols)\n{}", &source[..start], &source[end..]),
        )
        .unwrap();

        for offset in [0, 1] {
            let (size, body) = sized_review(json!({ "schematic": root, "offset": offset })).await;
            let report = &body["design_review"];
            assert!(
                size > MAX_REVIEW_RESPONSE_CHARS,
                "the fixture must overflow"
            );
            assert_eq!(
                report["verdict"],
                "INCOMPLETE — review could not evaluate the full design"
            );
            assert_eq!(report["diagnostics"].as_array().unwrap().len(), 300);
            assert!(report["findings_page"]["returned"].as_u64().unwrap() > 1);
            assert!(report["findings_page"]["omitted"].as_u64().unwrap() > 0);
        }
    }

    #[tokio::test]
    async fn the_report_file_holds_every_finding() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("large.kicad_sch");
        let output = tmp.path().join("reports/review.json");
        std::fs::write(&root, faulty_schematic(150)).unwrap();

        let (size, body) = sized_review(json!({ "schematic": root, "output": output })).await;
        assert!(size <= MAX_REVIEW_RESPONSE_CHARS, "{size} characters");
        assert_eq!(body["design_review"]["report_file"]["written"], true);
        assert_eq!(body["design_review"]["report_file"]["findings"], 300);
        let report: Value =
            serde_json::from_str(&std::fs::read_to_string(&output).unwrap()).unwrap();
        assert_eq!(
            report["design_review"]["findings"]
                .as_array()
                .unwrap()
                .len(),
            300
        );
        assert_eq!(
            report["design_review"]["verdict"],
            body["design_review"]["verdict"]
        );
    }

    #[tokio::test]
    async fn a_report_never_replaces_a_design_file() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root.kicad_sch");
        std::fs::write(&root, single_unit_schematic("")).unwrap();
        let before = std::fs::read_to_string(&root).unwrap();

        for output in [
            root.clone(),
            tmp.path().to_path_buf(),
            root.join("review.json"),
        ] {
            let result = handle_run_design_review(
                &json!({ "schematic": root, "output": output }),
                &test_ctx(),
            )
            .await
            .unwrap();
            assert!(result.is_error, "{}", output.display());
        }
        assert_eq!(std::fs::read_to_string(&root).unwrap(), before);
    }

    #[tokio::test]
    async fn blank_schematic_is_incomplete_instead_of_looking_good() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("blank.kicad_sch");
        std::fs::write(&root, format_blank_schematic()).unwrap();

        let result = review(&root, None).await;
        let report = &result["design_review"];
        assert_eq!(report["status"], "partial");
        assert_eq!(
            report["verdict"],
            "INCOMPLETE — review could not evaluate the full design"
        );
        assert_eq!(report["coverage"]["schematic"]["symbol_instances"], 0);
        assert!(report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "zero_symbol_instances"));
        assert!(report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "zero_named_nets"));
    }

    #[tokio::test]
    async fn hierarchical_child_is_included_in_coverage_and_audits() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root.kicad_sch");
        let child = tmp.path().join("power.kicad_sch");
        std::fs::write(&root, root_with_child("power.kicad_sch")).unwrap();
        std::fs::write(&child, single_unit_schematic("")).unwrap();

        let result = review(&root, None).await;
        let report = &result["design_review"];
        assert_eq!(report["coverage"]["schematic"]["sheet_instances"], 2);
        assert_eq!(report["coverage"]["schematic"]["schematic_files"], 2);
        assert_eq!(report["coverage"]["schematic"]["symbol_instances"], 1);
        assert_ne!(report["verdict"], "LOOKS GOOD — no critical issues found");
        assert!(report["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|finding| finding["source"] == child.display().to_string()));
    }

    #[test]
    fn every_standalone_schematic_audit_declares_hierarchy_scope() {
        for name in [
            "audit_decoupling",
            "audit_connections",
            "audit_power_rails",
            "check_bom_health",
        ] {
            let tool = tools()
                .into_iter()
                .find(|tool| tool.name == name)
                .expect("standalone audit must exist");
            assert_eq!(
                tool.input_schema["properties"]["schematic_scope"]["enum"],
                json!(["file", "hierarchy"]),
                "{name} must make its schematic scope explicit"
            );
            assert_eq!(
                tool.input_schema["properties"]["schematic_scope"]["default"], "file",
                "{name} must preserve the existing one-file default"
            );
        }
    }

    #[tokio::test]
    async fn hierarchy_scope_counts_reused_child_instances_for_every_audit() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root.kicad_sch");
        let child = tmp.path().join("shared.kicad_sch");
        std::fs::write(&root, root_with_reused_child("shared.kicad_sch")).unwrap();
        std::fs::write(&child, single_unit_schematic("")).unwrap();
        let args = json!({
            "schematic": root.display().to_string(),
            "schematic_scope": "hierarchy"
        });

        let results = [
            handle_audit_decoupling(&args, &test_ctx()).await.unwrap(),
            handle_audit_connections(&args, &test_ctx()).await.unwrap(),
            handle_audit_power_rails(&args, &test_ctx()).await.unwrap(),
            handle_check_bom_health(&args, &test_ctx()).await.unwrap(),
        ];

        for result in results {
            let audit = tool_json(result);
            assert_eq!(audit["schematic_scope"], "hierarchy", "{audit}");
            assert_eq!(audit["status"], "complete", "{audit}");
            assert_eq!(audit["coverage"]["sheet_instances"], 3, "{audit}");
            assert_eq!(audit["coverage"]["schematic_files"], 2, "{audit}");
            assert_eq!(audit["coverage"]["symbol_instances"], 2, "{audit}");
            assert_eq!(audit["sheet_results"].as_array().unwrap().len(), 3);
            assert!(audit["diagnostics"].as_array().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn design_review_uses_shared_instance_aware_hierarchy_coverage() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root.kicad_sch");
        let child = tmp.path().join("shared.kicad_sch");
        std::fs::write(&root, root_with_reused_child("shared.kicad_sch")).unwrap();
        std::fs::write(&child, single_unit_schematic("")).unwrap();

        let result = review(&root, None).await;
        let report = &result["design_review"];
        assert_eq!(report["coverage"]["schematic"]["sheet_instances"], 3);
        assert_eq!(report["coverage"]["schematic"]["schematic_files"], 2);
        assert_eq!(report["coverage"]["schematic"]["symbol_instances"], 2);
        assert_eq!(
            report["audits"]["bom_health"]["requested"], 2,
            "file-level review work remains deduplicated even though coverage is instance-aware"
        );
    }

    #[tokio::test]
    async fn standalone_file_scope_remains_the_default() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root.kicad_sch");
        let child = tmp.path().join("child.kicad_sch");
        std::fs::write(&root, root_with_child("child.kicad_sch")).unwrap();
        std::fs::write(&child, single_unit_schematic("")).unwrap();

        let result = tool_json(
            handle_check_bom_health(
                &json!({"schematic": root.display().to_string()}),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(result["schematic_scope"], "file");
        assert_eq!(result["status"], "complete");
        assert_eq!(result["total_components"], 0);
        assert_eq!(result["coverage"]["sheet_instances"], 1);
        assert_eq!(result["coverage"]["schematic_files"], 1);
        assert_eq!(result["coverage"]["symbol_instances"], 0);
    }

    #[tokio::test]
    async fn invalid_schematic_scope_is_a_structured_argument_error() {
        let result = handle_check_bom_health(
            &json!({"schematic": "unused.kicad_sch", "schematic_scope": "project"}),
            &test_ctx(),
        )
        .await
        .unwrap();
        assert!(result.is_error);
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("argument error must be text JSON")
        };
        let body: Value = serde_json::from_str(text).unwrap();
        assert_eq!(body["error"]["kind"], "invalid_argument");
        assert_eq!(body["error"]["field"], "schematic_scope");
    }

    #[tokio::test]
    async fn missing_or_cyclic_hierarchy_is_incomplete_with_diagnostics() {
        let tmp = TempDir::new().unwrap();
        let missing_root = tmp.path().join("missing_root.kicad_sch");
        std::fs::write(&missing_root, root_with_child("missing.kicad_sch")).unwrap();

        let missing = tool_json(
            handle_check_bom_health(
                &json!({
                    "schematic": missing_root.display().to_string(),
                    "schematic_scope": "hierarchy"
                }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(missing["status"], "partial", "{missing}");
        assert!(missing["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["code"] == "hierarchy_error"));

        let cyclic_root = tmp.path().join("cyclic_root.kicad_sch");
        std::fs::write(&cyclic_root, root_with_child("cyclic_root.kicad_sch")).unwrap();
        let cyclic = tool_json(
            handle_check_bom_health(
                &json!({
                    "schematic": cyclic_root.display().to_string(),
                    "schematic_scope": "hierarchy"
                }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );
        assert_eq!(cyclic["status"], "partial", "{cyclic}");
        assert!(cyclic["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|diagnostic| diagnostic["message"]
                .as_str()
                .is_some_and(|message| message.contains("cycle detected"))));
    }

    #[tokio::test]
    async fn clean_single_sheet_can_still_look_good() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("clean.kicad_sch");
        std::fs::write(
            &root,
            single_unit_schematic("Resistor_SMD:R_0603_1608Metric"),
        )
        .unwrap();

        let result = review(&root, None).await;
        let report = &result["design_review"];
        assert_eq!(report["status"], "complete");
        assert_eq!(result["outcome"]["status"], "complete");
        assert_eq!(result["outcome"]["target"], root.display().to_string());
        assert_eq!(report["verdict"], "LOOKS GOOD — no critical issues found");
        assert_eq!(report["coverage"]["schematic"]["symbol_instances"], 1);
        assert_eq!(report["coverage"]["schematic"]["named_nets"], 1);
    }

    /// A multi-unit part is counted, not held against the review: the audits
    /// walk each placement's own pins, so nothing about it is unreviewed.
    #[tokio::test]
    async fn multi_unit_symbol_is_counted_without_degrading_the_review() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("multi.kicad_sch");
        std::fs::write(&root, multi_unit_schematic()).unwrap();

        let result = review(&root, None).await;
        let report = &result["design_review"];
        assert_eq!(report["status"], "complete");
        assert_eq!(report["coverage"]["schematic"]["multi_unit_symbols"], 1);
        assert!(report["diagnostics"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unresolved_library_symbol_is_reported_as_partial_coverage() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("unresolved.kicad_sch");
        std::fs::write(&root, unresolved_symbol_schematic()).unwrap();

        let result = review(&root, None).await;
        let report = &result["design_review"];
        assert_eq!(report["status"], "partial");
        assert_eq!(report["coverage"]["schematic"]["unresolved_symbols"], 1);
        assert!(report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "unresolved_library_symbol"));
    }

    #[tokio::test]
    async fn supplied_board_with_zero_footprints_is_incomplete() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("clean.kicad_sch");
        let board = tmp.path().join("empty.kicad_pcb");
        std::fs::write(
            &root,
            single_unit_schematic("Resistor_SMD:R_0603_1608Metric"),
        )
        .unwrap();
        std::fs::write(
            &board,
            "(kicad_pcb (version 20250610) (generator pcbnew) (layers (0 \"F.Cu\" signal) (31 \"B.Cu\" signal)))",
        )
        .unwrap();

        let result = review(&root, Some(&board)).await;
        let report = &result["design_review"];
        assert_eq!(report["status"], "partial");
        assert_eq!(report["coverage"]["board"]["footprints"], 0);
        assert!(report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "zero_footprints"));
    }

    /// A board KiCad wrote, in KiCad's own tab-indented layout, with pads
    /// where pads actually live: nested inside each `(footprint …)`.
    fn board_with_two_pads() -> &'static str {
        "(kicad_pcb\n\
         \t(version 20260206)\n\
         \t(generator \"pcbnew\")\n\
         \t(layers\n\t\t(0 \"F.Cu\" signal)\n\t\t(31 \"B.Cu\" signal)\n\t)\n\
         \t(footprint \"Resistor_SMD:R_0603_1608Metric\"\n\
         \t\t(layer \"F.Cu\")\n\
         \t\t(at 10 10)\n\
         \t\t(pad \"1\" smd roundrect\n\t\t\t(at -0.8 0)\n\t\t\t(size 0.9 0.95)\n\t\t)\n\
         \t\t(pad \"2\" smd roundrect\n\t\t\t(at 0.8 0)\n\t\t\t(size 0.9 0.95)\n\t\t)\n\
         \t)\n\
         )"
    }

    /// #247: this review never consulted DRC. It ran four schematic audits
    /// plus a DFM check, found nothing, and said `LOOKS GOOD` about a board
    /// carrying 25 DRC errors and an unrouted net.
    ///
    /// The test context has no kicad-cli, so DRC cannot run — which is the
    /// case that matters: missing evidence must produce `INCOMPLETE`, not a
    /// verdict that quietly means "clean except for everything I didn't
    /// check".
    #[tokio::test]
    async fn a_board_review_without_drc_evidence_cannot_look_good() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("clean.kicad_sch");
        let board = tmp.path().join("two_pads.kicad_pcb");
        std::fs::write(
            &root,
            single_unit_schematic("Resistor_SMD:R_0603_1608Metric"),
        )
        .unwrap();
        std::fs::write(&board, board_with_two_pads()).unwrap();

        let result = review(&root, Some(&board)).await;
        let report = &result["design_review"];

        assert_eq!(report["status"], "partial");
        assert_eq!(result["outcome"]["status"], "partial");
        assert_eq!(result["outcome"]["retry"]["scope"], "failed_checks");
        assert!(result["outcome"]["diagnostic_count"].as_u64().unwrap() > 0);
        assert_eq!(
            report["verdict"],
            "INCOMPLETE — review could not evaluate the full design"
        );
        assert!(report["drc"].is_null(), "no DRC ran, so no DRC summary");
        assert!(report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "drc_unavailable"));
    }

    /// A schematic-only review is unaffected: DRC is required when a board is
    /// in scope, not always. Otherwise this change would make every
    /// schematic review permanently INCOMPLETE.
    #[tokio::test]
    async fn a_schematic_only_review_does_not_need_drc() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("clean.kicad_sch");
        std::fs::write(
            &root,
            single_unit_schematic("Resistor_SMD:R_0603_1608Metric"),
        )
        .unwrap();

        let result = review(&root, None).await;
        let report = &result["design_review"];
        assert_eq!(report["status"], "complete");
        assert!(!report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "drc_unavailable"));
    }

    /// #246: `find_all` is direct-children-only and pads are nested, so the
    /// old `tree.find_all("pad")` on the board root reported 0 for every board
    /// ever reviewed — including this one, which plainly has two.
    #[tokio::test]
    async fn board_coverage_counts_pads_inside_footprints() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("clean.kicad_sch");
        let board = tmp.path().join("two_pads.kicad_pcb");
        std::fs::write(
            &root,
            single_unit_schematic("Resistor_SMD:R_0603_1608Metric"),
        )
        .unwrap();
        std::fs::write(&board, board_with_two_pads()).unwrap();

        let result = review(&root, Some(&board)).await;
        let report = &result["design_review"];
        assert_eq!(report["coverage"]["board"]["footprints"], 1);
        assert_eq!(report["coverage"]["board"]["pads"], 2);
        assert!(
            !report["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["code"] == "zero_pads"),
            "a board with pads must not be flagged as unread: {report}"
        );
    }

    /// Footprints but no pads is not a design, it is a failed read — and #185's
    /// coverage guard checked footprints and nets but never pads, so the
    /// impossible count passed straight through to a `LOOKS GOOD` verdict.
    #[tokio::test]
    async fn a_board_whose_footprints_have_no_pads_cannot_be_reviewed() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("clean.kicad_sch");
        let board = tmp.path().join("padless.kicad_pcb");
        std::fs::write(
            &root,
            single_unit_schematic("Resistor_SMD:R_0603_1608Metric"),
        )
        .unwrap();
        std::fs::write(
            &board,
            "(kicad_pcb\n\
             \t(version 20260206)\n\
             \t(generator \"pcbnew\")\n\
             \t(footprint \"Resistor_SMD:R_0603_1608Metric\"\n\
             \t\t(layer \"F.Cu\")\n\
             \t\t(at 10 10)\n\
             \t)\n\
             )",
        )
        .unwrap();

        let result = review(&root, Some(&board)).await;
        let report = &result["design_review"];
        assert_eq!(report["coverage"]["board"]["footprints"], 1);
        assert_eq!(report["coverage"]["board"]["pads"], 0);
        assert_eq!(report["status"], "partial");
        assert_ne!(report["verdict"], "LOOKS GOOD — no critical issues found");
        assert!(report["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["code"] == "zero_pads"));
    }
}

/// The audits used to resolve a pin's net by scanning the file for a label
/// within 0.5 mm of it. On a sheet drawn the normal way — a wire from the pin
/// to a label somewhere along it, rails named by power symbols — almost every
/// pin was netless, so `audit_decoupling` reported decoupled ICs as
/// undecoupled, `audit_power_rails` reported capped rails as uncapped and did
/// not see power-symbol rails at all, and `run_design_review` returned
/// NOT READY on a correct schematic. These sheets are that shape.
#[cfg(test)]
mod net_resolution_tests {
    use super::*;
    use crate::tools::placed_pins_by_reference;
    use std::io::Write;

    fn sheet(body: &str) -> tempfile::NamedTempFile {
        let mut file = tempfile::NamedTempFile::with_suffix(".kicad_sch").unwrap();
        file.write_all(body.as_bytes()).unwrap();
        file.flush().unwrap();
        file
    }

    fn audit_json(result: CallToolResult) -> Value {
        assert!(!result.is_error, "audit failed: {:?}", result.content);
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("audit result must be text JSON")
        };
        serde_json::from_str(text).expect("audit result must be valid JSON")
    }

    /// U1's VCC pin, a wire to a `VBUS` label 20 mm away, C1 (100 nF) hanging
    /// off that wire under a junction dot, a test point at the wire's far end,
    /// and a `+3V3` rail named by a power symbol with C2 (10 µF) on it.
    ///
    /// Nothing here is near enough to a label for the old scan: C1's pin is
    /// 11.8 mm from the `VBUS` label, and `+3V3` has no label at all.
    const WIRED_SHEET: &str = r##"(kicad_sch
  (version 20250610)
  (generator "konnect")
  (generator_version "10.0")
  (uuid "11111111-1111-4111-8111-111111111111")
  (paper "A4")
  (lib_symbols
    (symbol "power:+3V3"
      (power)
      (symbol "+3V3_0_1"
        (pin power_in line (at 0 0 270) (length 0) (name "+3V3") (number "1"))
      )
    )
    (symbol "Device:C"
      (symbol "C_1_1"
        (pin passive line (at 0 3.81 270) (length 2.54) (name "~") (number "1"))
        (pin passive line (at 0 -3.81 90) (length 2.54) (name "~") (number "2"))
      )
    )
    (symbol "Connector:TestPoint"
      (symbol "TestPoint_1_1"
        (pin passive line (at 0 0 90) (length 0) (name "~") (number "1"))
      )
    )
    (symbol "MCU:U"
      (symbol "U_1_1"
        (pin power_in line (at 0 0 180) (length 2.54) (name "VCC") (number "1"))
      )
    )
  )
  (wire (pts (xy 100 100) (xy 130 100)) (uuid "aaaaaaaa-0000-4000-8000-000000000001"))
  (wire (pts (xy 110 106.19) (xy 110 100)) (uuid "aaaaaaaa-0000-4000-8000-000000000002"))
  (wire (pts (xy 140 120) (xy 140 130)) (uuid "aaaaaaaa-0000-4000-8000-000000000003"))
  (junction (at 110 100) (uuid "bbbbbbbb-0000-4000-8000-000000000001"))
  (label "VBUS" (at 120 100 0) (uuid "cccccccc-0000-4000-8000-000000000001"))
  (symbol
    (lib_id "MCU:U")
    (at 100 100 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000001")
    (property "Reference" "U1" (at 100 100 0))
    (property "Value" "MCU" (at 100 100 0))
    (property "Footprint" "Package_QFP:LQFP-48_7x7mm_P0.5mm" (at 100 100 0))
  )
  (symbol
    (lib_id "Device:C")
    (at 110 110 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000002")
    (property "Reference" "C1" (at 110 110 0))
    (property "Value" "100nF" (at 110 110 0))
    (property "Footprint" "Capacitor_SMD:C_0402_1005Metric" (at 110 110 0))
  )
  (symbol
    (lib_id "Connector:TestPoint")
    (at 130 100 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000003")
    (property "Reference" "TP1" (at 130 100 0))
    (property "Value" "TestPoint" (at 130 100 0))
    (property "Footprint" "TestPoint:TestPoint_Pad_D1.0mm" (at 130 100 0))
  )
  (symbol
    (lib_id "power:+3V3")
    (at 140 120 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000004")
    (property "Reference" "#PWR01" (at 140 120 0))
    (property "Value" "+3V3" (at 140 120 0))
  )
  (symbol
    (lib_id "Device:C")
    (at 140 133.81 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000005")
    (property "Reference" "C2" (at 140 133.81 0))
    (property "Value" "10uF" (at 140 133.81 0))
    (property "Footprint" "Capacitor_SMD:C_0805_2012Metric" (at 140 133.81 0))
  )
)
"##;

    /// A capacitor reaches a power pin through the wire they share, not by
    /// sitting on top of the label that names it.
    #[tokio::test]
    async fn a_capacitor_across_a_wire_decouples_the_pin_at_the_other_end() {
        let file = sheet(WIRED_SHEET);
        let body = audit_json(
            handle_audit_decoupling(
                &json!({ "schematic": file.path().to_str().unwrap() }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );

        assert_eq!(body["total_power_pins"], 1, "{body}");
        assert_eq!(body["pass_count"], 1, "{body}");
        assert_eq!(body["findings"].as_array().unwrap().len(), 0, "{body}");
    }

    /// A rail named by a power symbol is a rail, and the caps, bulk caps and
    /// test points on it are found through the same graph.
    #[tokio::test]
    async fn a_power_symbol_rail_is_audited_like_a_labelled_one() {
        let file = sheet(WIRED_SHEET);
        let body = audit_json(
            handle_audit_power_rails(
                &json!({ "schematic": file.path().to_str().unwrap() }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );

        assert_eq!(body["power_nets"], json!(["+3V3", "VBUS"]), "{body}");

        let findings = body["findings"].as_array().unwrap();
        assert!(
            !findings
                .iter()
                .any(|finding| finding["severity"] == "error"),
            "both rails are decoupled: {body}"
        );
        // VBUS carries only a 100 nF part, and only +3V3 lacks a test point.
        let issues: Vec<&str> = findings
            .iter()
            .map(|finding| finding["issue"].as_str().unwrap())
            .collect();
        assert_eq!(
            issues,
            [
                "Power rail 'VBUS' has no bulk capacitance (>= 10uF)",
                "Power rail '+3V3' has no test point"
            ],
            "{body}"
        );
    }

    /// The real KiCad fixture. Provenance, KiCad's own netlist and the ERC
    /// precedence statements are in `two_name_nets.README.md`; the assertions
    /// below are that table, not this crate's opinion of it.
    const TWO_NAME_NETS: &str = include_str!("../../tests/fixtures/two_name_nets.kicad_sch");

    /// `U1.8` and the capacitors share the `+3V3` rail and no wire. KiCad nets
    /// them together (5 pins on `+3V3`), so the audit has to as well.
    #[tokio::test]
    async fn a_capacitor_on_another_stub_of_the_rail_decouples_the_pin() {
        let file = sheet(TWO_NAME_NETS);
        let body = audit_json(
            handle_audit_decoupling(
                &json!({ "schematic": file.path().to_str().unwrap() }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );

        assert_eq!(body["total_power_pins"], 1, "{body}");
        assert_eq!(body["pass_count"], 1, "{body}");
        assert_eq!(body["findings"].as_array().unwrap().len(), 0, "{body}");
    }

    /// Three rails, one entry each, under the name KiCad prints — and nothing
    /// to report: `+3V3` and `SYS` carry bulk capacitance and a test point, and
    /// `RETURN` is ground under a global label's name.
    ///
    /// Every failure mode this fixture exists for lands here: a rail counted
    /// once per stub or once per alias, a rail whose capacitors resolved to a
    /// different name, and a ground net reported as an undecoupled rail because
    /// only its winning name was read.
    #[tokio::test]
    async fn each_rail_is_audited_once_under_kicads_name() {
        let file = sheet(TWO_NAME_NETS);
        let body = audit_json(
            handle_audit_power_rails(
                &json!({ "schematic": file.path().to_str().unwrap() }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );

        assert_eq!(
            body["power_nets"],
            json!(["+3V3", "RETURN", "SYS"]),
            "{body}"
        );
        assert_eq!(
            body["findings"].as_array().unwrap(),
            &vec![] as &Vec<Value>,
            "{body}"
        );
    }

    /// `R1`/`R2` pull `SDA`/`SCL` up to a rail KiCad calls `SYS`, because the
    /// global label outranks the `+5V` symbol beside it, and they sit on
    /// segments joined to `U1`'s pins by name. Reading the winning name alone,
    /// or the wire alone, reports both pull-ups missing.
    #[tokio::test]
    async fn a_pull_up_behind_a_global_alias_is_found() {
        let findings = connection_findings(TWO_NAME_NETS).await;
        assert!(findings.is_empty(), "{findings:?}");
    }

    /// The `+3V3` rail of [`WIRED_SHEET`] with a `VCC` label on it as well —
    /// one net, two names, which is how a rail named by a power symbol and
    /// labelled for readability is drawn.
    ///
    /// Both names were listed as rails while every capacitor resolved to one of
    /// them, so the other was reported as an `error`-severity undecoupled rail,
    /// and which of the two it was moved between runs. Twenty runs, because the
    /// name came out of `HashMap` order.
    #[tokio::test]
    async fn a_rail_named_twice_is_audited_as_one_rail() {
        let sheet_text = WIRED_SHEET.replace(
            "  (junction (at 110 100)",
            "  (label \"VCC\" (at 140 125 0) (uuid \"cccccccc-0000-4000-8000-000000000002\"))\n  (junction (at 110 100)",
        );

        for attempt in 0..20 {
            let file = sheet(&sheet_text);
            let body = audit_json(
                handle_audit_power_rails(
                    &json!({ "schematic": file.path().to_str().unwrap() }),
                    &test_ctx(),
                )
                .await
                .unwrap(),
            );

            // `+3V3` is the power symbol's name and KiCad's own choice over the
            // label's; `VCC` is the same net and not a rail of its own.
            assert_eq!(
                body["power_nets"],
                json!(["+3V3", "VBUS"]),
                "attempt {attempt}: {body}"
            );
            let errors: Vec<&str> = body["findings"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|finding| finding["severity"] == "error")
                .map(|finding| finding["issue"].as_str().unwrap())
                .collect();
            assert!(
                errors.is_empty(),
                "attempt {attempt}: C2 decouples that rail under either name: {errors:?}"
            );
        }
    }

    /// `run_design_review`'s coverage counts the rails power symbols name, and
    /// the review it fronts finds no fault on this sheet.
    #[tokio::test]
    async fn a_correctly_drawn_sheet_is_not_reported_as_not_ready() {
        let file = sheet(WIRED_SHEET);
        let body = audit_json(
            handle_run_design_review(
                &json!({ "schematic": file.path().to_str().unwrap(), "severity_filter": "info" }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );
        let review = &body["design_review"];

        assert_eq!(review["coverage"]["schematic"]["named_nets"], 2, "{review}");
        assert_eq!(review["errors"], 0, "{review}");
        assert!(
            !review["findings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|finding| finding["category"] == "decoupling"),
            "{review}"
        );
    }

    /// U2's SDA and SCL pins, each on a wire whose label sits 8 mm along it.
    /// `pull_ups` is R1 and R2 tying those wires to a `+3V3` power symbol —
    /// two resistors whose own pins are 5 mm from any label.
    fn i2c_sheet(pull_ups: &str) -> String {
        format!(
            r##"(kicad_sch
  (version 20250610)
  (generator "konnect")
  (generator_version "10.0")
  (uuid "11111111-1111-4111-8111-111111111111")
  (paper "A4")
  (lib_symbols
    (symbol "power:+3V3"
      (power)
      (symbol "+3V3_0_1"
        (pin power_in line (at 0 0 270) (length 0) (name "+3V3") (number "1"))
      )
    )
    (symbol "Device:R"
      (symbol "R_1_1"
        (pin passive line (at 0 2.54 270) (length 1.27) (name "~") (number "1"))
        (pin passive line (at 0 -2.54 90) (length 1.27) (name "~") (number "2"))
      )
    )
    (symbol "MCU:I2C"
      (symbol "I2C_1_1"
        (pin bidirectional line (at 0 0 180) (length 2.54) (name "SDA") (number "1"))
        (pin bidirectional line (at 0 -5.08 180) (length 2.54) (name "SCL") (number "2"))
      )
    )
  )
  (wire (pts (xy 100 100) (xy 115 100)) (uuid "aaaaaaaa-0000-4000-8000-000000000001"))
  (wire (pts (xy 100 105.08) (xy 125 105.08)) (uuid "aaaaaaaa-0000-4000-8000-000000000002"))
  (label "SDA" (at 108 100 0) (uuid "cccccccc-0000-4000-8000-000000000001"))
  (label "SCL" (at 108 105.08 0) (uuid "cccccccc-0000-4000-8000-000000000002"))
  (symbol
    (lib_id "MCU:I2C")
    (at 100 100 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000001")
    (property "Reference" "U2" (at 100 100 0))
    (property "Value" "SENSOR" (at 100 100 0))
    (property "Footprint" "Package_SO:SOIC-8_3.9x4.9mm_P1.27mm" (at 100 100 0))
  )
{pull_ups})
"##
        )
    }

    const I2C_PULL_UPS: &str = r##"  (symbol
    (lib_id "Device:R")
    (at 115 97.46 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000002")
    (property "Reference" "R1" (at 115 97.46 0))
    (property "Value" "4.7k" (at 115 97.46 0))
    (property "Footprint" "Resistor_SMD:R_0402_1005Metric" (at 115 97.46 0))
  )
  (symbol
    (lib_id "Device:R")
    (at 125 102.54 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000003")
    (property "Reference" "R2" (at 125 102.54 0))
    (property "Value" "4.7k" (at 125 102.54 0))
    (property "Footprint" "Resistor_SMD:R_0402_1005Metric" (at 125 102.54 0))
  )
  (symbol
    (lib_id "power:+3V3")
    (at 115 94.92 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000004")
    (property "Reference" "#PWR02" (at 115 94.92 0))
    (property "Value" "+3V3" (at 115 94.92 0))
  )
  (symbol
    (lib_id "power:+3V3")
    (at 125 100 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000005")
    (property "Reference" "#PWR03" (at 125 100 0))
    (property "Value" "+3V3" (at 125 100 0))
  )
"##;

    async fn connection_findings(schematic: &str) -> Vec<Value> {
        let file = sheet(schematic);
        let body = audit_json(
            handle_audit_connections(
                &json!({ "schematic": file.path().to_str().unwrap() }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );
        body["findings"].as_array().unwrap().clone()
    }

    /// The missing pull-up this audit exists to report. A pin whose net the
    /// old scan could not resolve was skipped silently, so the fault went
    /// unreported — the same blindness as the false positives, pointing the
    /// other way.
    #[tokio::test]
    async fn a_missing_i2c_pull_up_is_reported_with_the_net_it_is_missing_from() {
        let findings = connection_findings(&i2c_sheet("")).await;
        let issues: Vec<&str> = findings
            .iter()
            .map(|finding| finding["issue"].as_str().unwrap())
            .collect();
        assert_eq!(
            issues,
            [
                "I2C SDA pin on U2 (net: SDA) has no pull-up resistor",
                "I2C SCL pin on U2 (net: SCL) has no pull-up resistor"
            ],
            "{findings:?}"
        );
    }

    /// And the same sheet with the pull-ups fitted is silent. Neither resistor
    /// pin sits on a label: one reaches its net down a wire, the other through
    /// the power symbol naming the rail.
    #[tokio::test]
    async fn a_pull_up_is_found_through_the_wire_and_the_power_symbol() {
        let findings = connection_findings(&i2c_sheet(I2C_PULL_UPS)).await;
        assert!(findings.is_empty(), "{findings:?}");
    }

    /// A dual amplifier whose power pin lives on a third unit: unit 1 at
    /// (100, 100) and unit 2 at (100, 120) carry only an output, unit 3 at
    /// (140, 100) carries `V+`, wired to a `VCC` label with C1 on it.
    ///
    /// Every pin sits at its unit's origin, so a walk that superimposes all
    /// three units reports a `V+` pin at (100, 100) and (100, 120) too — where
    /// no rail is drawn (#182).
    const MULTI_UNIT_POWER_SHEET: &str = r##"(kicad_sch
  (version 20250610)
  (generator "konnect")
  (generator_version "10.0")
  (uuid "11111111-1111-4111-8111-111111111111")
  (paper "A4")
  (lib_symbols
    (symbol "Device:C"
      (symbol "C_1_1"
        (pin passive line (at 0 3.81 270) (length 0) (name "~") (number "1"))
        (pin passive line (at 0 -3.81 90) (length 0) (name "~") (number "2"))
      )
    )
    (symbol "Amplifier:DUAL"
      (symbol "DUAL_1_1"
        (pin output line (at 0 0 180) (length 0) (name "OUT") (number "1"))
      )
      (symbol "DUAL_2_1"
        (pin output line (at 0 0 180) (length 0) (name "OUT") (number "7"))
      )
      (symbol "DUAL_3_1"
        (pin power_in line (at 0 0 270) (length 0) (name "V+") (number "8"))
      )
    )
  )
  (wire (pts (xy 140 100) (xy 160 100)) (uuid "aaaaaaaa-0000-4000-8000-000000000001"))
  (label "VCC" (at 150 100 0) (uuid "cccccccc-0000-4000-8000-000000000001"))
  (symbol
    (lib_id "Amplifier:DUAL")
    (at 100 100 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000001")
    (property "Reference" "U1" (at 100 100 0))
    (property "Value" "DUAL" (at 100 100 0))
    (property "Footprint" "Package_SO:SOIC-8_3.9x4.9mm_P1.27mm" (at 100 100 0))
  )
  (symbol
    (lib_id "Amplifier:DUAL")
    (at 100 120 0)
    (unit 2)
    (uuid "dddddddd-0000-4000-8000-000000000002")
    (property "Reference" "U1" (at 100 120 0))
    (property "Value" "DUAL" (at 100 120 0))
    (property "Footprint" "Package_SO:SOIC-8_3.9x4.9mm_P1.27mm" (at 100 120 0))
  )
  (symbol
    (lib_id "Amplifier:DUAL")
    (at 140 100 0)
    (unit 3)
    (uuid "dddddddd-0000-4000-8000-000000000003")
    (property "Reference" "U1" (at 140 100 0))
    (property "Value" "DUAL" (at 140 100 0))
    (property "Footprint" "Package_SO:SOIC-8_3.9x4.9mm_P1.27mm" (at 140 100 0))
  )
  (symbol
    (lib_id "Device:C")
    (at 150 103.81 0)
    (unit 1)
    (uuid "dddddddd-0000-4000-8000-000000000004")
    (property "Reference" "C1" (at 150 103.81 0))
    (property "Value" "100nF" (at 150 103.81 0))
    (property "Footprint" "Capacitor_SMD:C_0402_1005Metric" (at 150 103.81 0))
  )
)
"##;

    /// The power pin belongs to the unit that draws it: one pin, decoupled,
    /// and no phantom copy of it reported at the other two placements.
    #[tokio::test]
    async fn a_power_pin_is_audited_only_at_the_unit_that_draws_it() {
        let file = sheet(MULTI_UNIT_POWER_SHEET);
        let body = audit_json(
            handle_audit_decoupling(
                &json!({ "schematic": file.path().to_str().unwrap() }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );

        assert_eq!(body["total_power_pins"], 1, "{body}");
        assert_eq!(body["pass_count"], 1, "{body}");
        assert_eq!(body["findings"].as_array().unwrap().len(), 0, "{body}");
    }

    /// Two 60 nF parts pass 100 nF together, but none does alone. Neither an
    /// accusation nor silence: a note, and the pin still counts as decoupled.
    #[tokio::test]
    async fn several_small_capacitors_are_noted() {
        let start = MULTI_UNIT_POWER_SHEET.rfind("  (symbol\n").unwrap();
        let end = MULTI_UNIT_POWER_SHEET.rfind(')').unwrap();
        let second = MULTI_UNIT_POWER_SHEET[start..end]
            .replace("\"C1\"", "\"C2\"")
            .replace("150 103.81", "160 103.81")
            .replace("000000000004", "000000000005");
        let file = sheet(
            &format!("{}{second})\n", &MULTI_UNIT_POWER_SHEET[..end]).replace("100nF", "60nF"),
        );
        let body = audit_json(
            handle_audit_decoupling(
                &json!({ "schematic": file.path().to_str().unwrap() }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );

        assert_eq!(body["pass_count"], 1, "{body}");
        assert_eq!(body["power_pin_nets"][0]["capacitance_nf"], 120.0, "{body}");
        let findings = body["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{body}");
        assert_eq!(findings[0]["severity"], "info");
        assert_eq!(findings[0]["rule"], "no_single_100nf_capacitor");
    }

    /// The same sheet through `run_design_review`: a multi-unit part no longer
    /// makes the review incomplete, because its units are now audited.
    #[tokio::test]
    async fn a_multi_unit_part_no_longer_holds_the_review_open() {
        let file = sheet(MULTI_UNIT_POWER_SHEET);
        let body = audit_json(
            handle_run_design_review(
                &json!({ "schematic": file.path().to_str().unwrap() }),
                &test_ctx(),
            )
            .await
            .unwrap(),
        );
        let review = &body["design_review"];

        assert_eq!(review["status"], "complete", "{review}");
        assert_eq!(review["coverage"]["schematic"]["multi_unit_symbols"], 1);
        assert_eq!(review["errors"], 0, "{review}");
    }

    /// A real three-unit part from the KiCAD demos: each ECC83 placement walks
    /// its own pins and no others. The two triodes and the heater are placed
    /// apart, so a unit-agnostic walk would put pins 4/5/9 on a triode's
    /// coordinates and report nets from there.
    ///
    /// Asserted on the pins the audits walk rather than on their findings:
    /// this sheet labels none of the nets at those pins.
    #[test]
    fn each_placed_ecc83_unit_walks_only_its_own_pins() {
        let tree = konnect_sexp::parser::parse_sexp(include_str!(
            "../../tests/fixtures/ecc83_multiunit.kicad_sch"
        ))
        .unwrap();

        let tube_units: Vec<(u32, Vec<String>)> = placed_pins_by_reference(&tree)
            .into_iter()
            .filter(|(inst, _)| inst.lib_id.ends_with(":ECC83"))
            .map(|(inst, pins)| {
                let mut numbers: Vec<String> =
                    pins.into_iter().map(|(pin, _)| pin.number).collect();
                numbers.sort();
                (inst.unit, numbers)
            })
            .collect();

        assert_eq!(
            tube_units,
            vec![
                (1, vec!["6".into(), "7".into(), "8".into()]),
                (2, vec!["1".into(), "2".into(), "3".into()]),
                (3, vec!["4".into(), "5".into(), "9".into()]),
            ]
        );
    }
}

/// Findings that depend on more than one sheet. The project is KiCad 10.0.8's
/// own serialization; its README has KiCad's netlist, which is where the
/// expectations come from.
#[cfg(test)]
mod hierarchy_audit_tests {
    use super::*;

    const ROOT: &str = "hierarchy_nets.kicad_sch";

    struct Project(tempfile::TempDir);

    impl Project {
        fn new() -> Self {
            let source =
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hierarchy_nets");
            let tmp = tempfile::tempdir().unwrap();
            for file in ["hierarchy_nets", "supply", "sensor", "digital"] {
                let file = format!("{file}.kicad_sch");
                std::fs::copy(source.join(&file), tmp.path().join(&file)).unwrap();
            }
            Project(tmp)
        }

        fn replace(self, file: &str, changes: &[(&str, &str)]) -> Self {
            let path = self.0.path().join(file);
            let mut text = std::fs::read_to_string(&path).unwrap();
            for (from, to) in changes {
                assert!(text.contains(from), "{file} has no {from}");
                text = text.replace(from, to);
            }
            std::fs::write(path, text).unwrap();
            self
        }

        async fn audit(&self, audit: StandaloneSchematicAudit) -> Value {
            let args = json!({
                "schematic": self.0.path().join("hierarchy_nets.kicad_sch"),
                "schematic_scope": "hierarchy"
            });
            json_of(handle_scoped_schematic_audit(audit, &args, &test_ctx()).await)
        }
    }

    fn json_of(result: anyhow::Result<CallToolResult>) -> Value {
        let result = result.unwrap();
        assert!(!result.is_error);
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("audit result must be text JSON")
        };
        serde_json::from_str(text).unwrap()
    }

    /// `(severity, component, issue)` of every finding.
    fn findings(body: &Value) -> Vec<(&str, &str, &str)> {
        body["findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|finding| {
                (
                    finding["severity"].as_str().unwrap(),
                    finding["component"].as_str().unwrap_or(""),
                    finding["issue"].as_str().unwrap(),
                )
            })
            .collect()
    }

    /// `+3V3` is drawn on four files and decoupled on one of them.
    #[tokio::test]
    async fn a_rail_is_judged_once_across_every_sheet() {
        let body = Project::new()
            .audit(StandaloneSchematicAudit::PowerRails)
            .await;
        assert_eq!(body["status"], "complete", "{body}");
        assert_eq!(body["power_nets"], json!(["+3V3", "GND", "VDD_ANA"]));
        assert_eq!(
            findings(&body),
            [("info", "", "Power rail 'VDD_ANA' has no test point")]
        );
        let rail = &body["rails"][0];
        assert_eq!(rail["net"], "+3V3");
        assert_eq!(rail["sheet_instance_paths"].as_array().unwrap().len(), 5);
    }

    /// The other direction: a rail with no capacitor anywhere is one error,
    /// not one per sheet and not silence.
    #[tokio::test]
    async fn a_rail_without_any_capacitor_is_one_error() {
        let body = Project::new()
            .replace(
                "supply.kicad_sch",
                &[("\"C1\"", "\"X1\""), ("\"C2\"", "\"X2\"")],
            )
            .audit(StandaloneSchematicAudit::PowerRails)
            .await;
        let errors: Vec<_> = findings(&body)
            .into_iter()
            .filter(|(severity, ..)| *severity == "error")
            .collect();
        assert_eq!(
            errors,
            [(
                "error",
                "",
                "Power rail '+3V3' has no decoupling capacitors"
            )]
        );
    }

    /// With the sheet that holds the capacitors gone, "none" is not known.
    #[tokio::test]
    async fn a_missing_sheet_lowers_what_was_not_found() {
        let project = Project::new();
        std::fs::remove_file(project.0.path().join("supply.kicad_sch")).unwrap();
        let body = project.audit(StandaloneSchematicAudit::PowerRails).await;
        assert_eq!(body["status"], "partial");
        assert!(findings(&body).contains(&(
            "warning",
            "",
            "Power rail '+3V3' has no decoupling capacitors on the sheets that could be read"
        )));
    }

    /// The op-amps have 10 nF each and a rail with 22 uF on another sheet. The
    /// 10 nF used to pass, because only its presence was checked.
    #[tokio::test]
    async fn small_or_distant_decoupling_is_a_warning_with_its_value() {
        let body = Project::new()
            .audit(StandaloneSchematicAudit::Decoupling)
            .await;
        let small = "Power pin 'V+' on U1 (net: VDD_ANA) has only 10nF (C4) on its sheet";
        let distant = |unit: &str| {
            format!(
                "Power pin 'VCC' on {unit} (net: +3V3) has no decoupling capacitor on its own \
                 sheet; the net has 10.1uF (C1, C2) on other sheets"
            )
        };
        assert_eq!(
            findings(&body),
            [
                ("warning", "U1", small),
                ("warning", "U3", &distant("U3")),
                ("warning", "U4", &distant("U4")),
                ("warning", "U1", small),
            ]
        );
        let net = &body["sheet_results"][1]["power_pin_nets"][0];
        assert_eq!(net["net"], "VDD_ANA", "{body}");
        assert_eq!(net["power_pins"], json!(["U1.8"]));
        assert_eq!(net["capacitance_nf"], 10.0);
        assert_eq!(net["capacitance_on_other_sheets_nf"], 22010.0);
    }

    #[tokio::test]
    async fn decoupling_severity_follows_what_is_known() {
        for (value, expected) in [
            ("100nF", None),
            ("0.1\u{b5}F", None),
            ("99n", Some(("warning", "decoupling_below_100nf"))),
            ("TBD", Some(("info", "decoupling_value_unreadable"))),
        ] {
            let body = Project::new()
                .replace("sensor.kicad_sch", &[("\"10nF\"", &format!("\"{value}\""))])
                .audit(StandaloneSchematicAudit::Decoupling)
                .await;
            let found = body["findings"]
                .as_array()
                .unwrap()
                .iter()
                .find(|finding| finding["component"] == "U1")
                .map(|finding| {
                    (
                        finding["severity"].as_str().unwrap(),
                        finding["rule"].as_str().unwrap(),
                    )
                });
            assert_eq!(found, expected, "{value}");
        }
    }

    #[test]
    fn capacitances_are_read_as_written_and_never_guessed() {
        for (value, nf) in [
            ("100nF", Some(100.0)),
            ("100n", Some(100.0)),
            ("0.1uF", Some(100.0)),
            ("0,1uF", Some(100.0)),
            (".1u", Some(100.0)),
            ("0.1 \u{b5}F", Some(100.0)),
            ("0.1\u{3bc}F", Some(100.0)),
            ("4u7", Some(4700.0)),
            ("4n7F", Some(4.7)),
            ("10uF 25V", Some(10_000.0)),
            ("100n/50V", Some(100.0)),
            ("100nF_X7R", Some(100.0)),
            ("1000pF", Some(1.0)),
            ("1F", Some(1e9)),
            ("104", None),
            ("C", None),
            ("", None),
            ("nF", None),
            ("2x10uF", None),
            ("1.2.3n", None),
            ("10nH", None),
        ] {
            assert_eq!(capacitance_nf(value), nf, "{value}");
        }
    }

    /// `~{HOLD}/~{RESET}/IO3` on `FLASH_IO3` is a data line. It is left out of
    /// the findings and named beside them.
    #[tokio::test]
    async fn a_multi_function_pin_wired_as_data_is_not_a_reset() {
        let project = Project::new();
        let body = project.audit(StandaloneSchematicAudit::Connections).await;
        // SDA and SCL have their pull-ups on the root sheet, so nothing at all.
        assert!(findings(&body).is_empty(), "{body}");
        let skipped = &body["pins_not_treated_as_reset"];
        assert_eq!(skipped.as_array().unwrap().len(), 1, "{body}");
        assert_eq!(skipped[0]["component"], "U4");
        assert_eq!(skipped[0]["reason"], "the net is named 'FLASH_IO3'");

        // An unhelpful net name, but the other end can only be data.
        let body = project
            .replace("digital.kicad_sch", &[("\"FLASH_IO3\"", "\"FLASH_X\"")])
            .audit(StandaloneSchematicAudit::Connections)
            .await;
        assert!(findings(&body).is_empty(), "{body}");
        assert_eq!(
            body["pins_not_treated_as_reset"][0]["reason"],
            "it is wired to data pin 'QSPI_SD3' of U3"
        );
    }

    #[tokio::test]
    async fn a_multi_function_pin_is_a_reset_or_a_note_without_that_evidence() {
        for (net, severity) in [("FLASH_RST", "warning"), ("FLASH_X", "info")] {
            let body = Project::new()
                .replace(
                    "digital.kicad_sch",
                    &[
                        ("\"FLASH_IO3\"", &format!("\"{net}\"")),
                        ("\"QSPI_SD3\"", "\"GPIO9\""),
                    ],
                )
                .audit(StandaloneSchematicAudit::Connections)
                .await;
            let found = findings(&body);
            assert_eq!(found.len(), 1, "{body}");
            assert_eq!(found[0].0, severity, "{body}");
            assert_eq!(body["findings"][0]["rule"], "reset_no_pull_up");
        }
    }

    /// U3's data pins, renamed so that the audits have something to ask of
    /// `D0` and `D1`, which reach the root through the bus `D[0..1]`.
    fn with_pins_on_the_bus(first: &str, second: &str) -> Project {
        Project::new().replace(
            "digital.kicad_sch",
            &[
                ("(name \"SDA\"", "(name \"X0\""),
                ("(name \"SCL\"", "(name \"X1\""),
                ("(name \"GPIO0\"", &format!("(name \"{first}\"")),
                ("(name \"GPIO1\"", &format!("(name \"{second}\"")),
            ],
        )
    }

    /// The pull-ups R1 and R2 are on the root, on the other side of the bus.
    #[tokio::test]
    async fn a_pull_up_behind_a_bus_is_found() {
        let body = with_pins_on_the_bus("SDA", "SCL")
            .audit(StandaloneSchematicAudit::Connections)
            .await;
        assert!(findings(&body).is_empty(), "{body}");

        // And missed when it is really missing.
        let body = with_pins_on_the_bus("SDA", "SCL")
            .replace(ROOT, &[("\"R1\"", "\"X1\"")])
            .audit(StandaloneSchematicAudit::Connections)
            .await;
        assert_eq!(
            findings(&body),
            [(
                "warning",
                "U3",
                "I2C SDA pin on U3 (net: D0) has no pull-up resistor"
            )]
        );
    }

    #[tokio::test]
    async fn a_capacitor_behind_a_bus_is_counted() {
        let body = with_pins_on_the_bus("VDDA", "GPIO1")
            .replace(ROOT, &[("\"R1\"", "\"C9\""), ("\"10k\"", "\"100nF\"")])
            .audit(StandaloneSchematicAudit::Decoupling)
            .await;
        assert!(
            findings(&body).contains(&(
                "warning",
                "U3",
                "Power pin 'VDDA' on U3 (net: D0) has no decoupling capacitor on its own sheet; \
                 the net has 100nF (C9) on other sheets"
            )),
            "{body}"
        );
    }

    /// The bus also goes to a sheet whose file is missing, where the pull-up may
    /// be. The finding stays, as a note that says so.
    #[tokio::test]
    async fn a_net_that_leaves_through_a_bus_to_an_unread_sheet_is_a_note() {
        let missing = r#"(sheet (at 76.2 40.64) (size 20.32 20.32)
            (uuid "11111111-2222-4333-8444-555555555555")
            (property "Sheetname" "Missing" (at 76.2 40 0))
            (property "Sheetfile" "missing.kicad_sch" (at 76.2 62 0))
            (pin "D[0..1]" bidirectional (at 76.2 45.72 180)
                (uuid "11111111-2222-4333-8444-666666666666")))
            (hierarchical_label "D[0..1]""#;
        let body = with_pins_on_the_bus("SDA", "SCL")
            .replace(ROOT, &[("\"R1\"", "\"X1\"")])
            .replace(
                "digital.kicad_sch",
                &[("(hierarchical_label \"D[0..1]\"", missing)],
            )
            .audit(StandaloneSchematicAudit::Connections)
            .await;
        assert_eq!(
            findings(&body),
            [(
                "info",
                "U3",
                "I2C SDA pin on U3 (net: D0) has no pull-up resistor; the net also goes \
                 through a bus to a sheet that was not read"
            )]
        );
    }

    /// The review gives the same judgement as the audits in hierarchy scope,
    /// and lists the reused sheet's finding once.
    #[tokio::test]
    async fn the_design_review_judges_the_hierarchy_too() {
        let project = Project::new();
        let body = json_of(
            handle_run_design_review(
                &json!({ "schematic": project.0.path().join("hierarchy_nets.kicad_sch") }),
                &test_ctx(),
            )
            .await,
        );
        let review = &body["design_review"];
        assert_eq!(review["errors"], 0, "{review}");
        assert_eq!(
            review["findings_by_rule"],
            json!([
                { "audit": "decoupling", "rule": "power_pin_decoupled_on_other_sheet", "severity": "warning", "count": 2 },
                { "audit": "decoupling", "rule": "decoupling_below_100nf", "severity": "warning", "count": 1 },
                { "audit": "power_rails", "rule": "rail_no_test_point", "severity": "info", "count": 1 },
            ])
        );
        let small = review["findings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|finding| finding["component"] == "U1")
            .unwrap();
        assert_eq!(small["sheet_instances"], 2);
        assert_eq!(
            review["audits"]["connections"]["pins_not_treated_as_reset"],
            1
        );
    }
}
