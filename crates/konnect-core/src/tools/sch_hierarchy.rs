//! `sch_hierarchy` toolset — sheet files, sheet object lifecycle (PR-A) plus
//! sheet pin lifecycle (PR-B): create a schematic file and set its page size;
//! add, edit, move, delete, duplicate a sheet; recursive hierarchy/page-numbering
//! queries; import/add/edit/delete sheet pins and a read-only pin/label sync
//! check.
//!
//! Every handler here is file-editing only — KiCAD's own IPC API has no
//! schematic-editing commands upstream (`schematic_commands.proto` is empty),
//! so there's no dual IPC/file path to maintain, unlike the PCB toolsets.

use super::sch_connectivity::{ConnectivityIndex, COINCIDENT_TOLERANCE};
use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tool;
use crate::tools::sheet_files::{
    journal_folder, relative_sheetfile, resolve, rewrite_board_sheetfiles, RenameSet,
    SheetHierarchy,
};
use crate::tools::{
    get_path, invalid_arg, opt_f64, opt_positive_f64, opt_str, project_name_for, require_f64,
    require_str, ToolContext, ToolDef,
};
use konnect_schematic_editor as cse;
use konnect_sexp::geometry::points_coincident;
use konnect_sexp::schematic::{
    extract_all_net_labels, extract_buses, extract_wires, format_hierarchical_sheet,
    HierarchicalSheetSpec, LabelKind, Wire,
};
use konnect_sexp::writer::{with_line_endings_of, write_atomic_if_unchanged, write_new_atomic};
use konnect_sexp::{
    commit_command, commit_file_transaction, parse_sexp, prepare_command, read_consistent,
    FileTransition, ItemAnchor, ItemId, SchematicCommand,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub fn tools() -> Vec<ToolDef> {
    vec![
        tool!(
            "create_schematic",
            "Create a new blank .kicad_sch schematic file, on A4 unless another paper \
             size is given. Use set_schematic_page to change it later.",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Full path for the new .kicad_sch file" },
                    "size": {
                        "type": "string",
                        "description": "Paper size, e.g. 'A4', 'A3', 'USLetter' (default 'A4')",
                        "enum": ["A0", "A1", "A2", "A3", "A4", "A5",
                                 "A", "B", "C", "D", "E",
                                 "USLetter", "USLegal", "USLedger"],
                        "default": "A4"
                    },
                    "portrait": {
                        "type": "boolean",
                        "description": "Portrait instead of the default landscape",
                        "default": false
                    }
                },
                "required": ["path"]
            }),
            |args, ctx| async move { handle_create_schematic(args, ctx).await }
        ),
        tool!(
            "set_schematic_page",
            "Set the sheet's paper size (A0-A5, A-E, USLetter, USLegal, USLedger) and \
             orientation. Content outside the frame still exports and still nets up, so a \
             too-small page is a silent defect — check the layout extents against the size.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to .kicad_sch file" },
                    "size": {
                        "type": "string",
                        "description": "Paper size, e.g. 'A4', 'A3', 'A2', 'USLetter'",
                        "enum": ["A0", "A1", "A2", "A3", "A4", "A5",
                                 "A", "B", "C", "D", "E",
                                 "USLetter", "USLegal", "USLedger"]
                    },
                    "portrait": {
                        "type": "boolean",
                        "description": "Portrait instead of the default landscape",
                        "default": false
                    }
                },
                "required": ["schematic", "size"]
            }),
            |args, ctx| async move { handle_set_page(args, ctx).await }
        ),
        tool!(
            "add_hierarchical_sheet",
            "Insert a hierarchical sheet into a parent schematic, linking it to a child \
             .kicad_sch file. Creates the child file (blank) if it doesn't exist yet, or \
             links to it as-is if it does — reusing an existing file places the *same* \
             sub-circuit at a second location (KiCAD's multi-instance sheet pattern) rather \
             than duplicating it. If the linked file already has symbols in it, their \
             hierarchical instance paths are patched immediately so ERC resolves them, and \
             paths naming a sheet that no longer exists are dropped. A sheet added inside a \
             child sheet is keyed from the project root through that sheet; a child sheet \
             placed more than once cannot take a new sheet.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the parent .kicad_sch file" },
                    "sheet_file": { "type": "string", "description": "Filename of the child .kicad_sch, resolved relative to the parent's directory" },
                    "sheet_name": { "type": "string", "description": "Display name (Sheetname property). Default: 'Sheet'" },
                    "x": { "type": "number", "description": "Top-left X in mm. Default: 50" },
                    "y": { "type": "number", "description": "Top-left Y in mm. Default: 50" },
                    "width": { "type": "number", "exclusiveMinimum": 0, "description": "Sheet box width in mm. Default: 80" },
                    "height": { "type": "number", "exclusiveMinimum": 0, "description": "Sheet box height in mm. Default: 50" },
                    "project_name": { "type": "string", "description": PLACED_PROJECT_NAME_DESC }
                },
                "required": ["schematic", "sheet_file"]
            }),
            |args, ctx| async move { handle_add_hierarchical_sheet(args, ctx).await }
        ),
        tool!(
            "edit_sheet",
            "Rename, resize, reposition, or repoint (Sheetfile) an existing sheet. Provide \
             at least one of: new_name, new_file, or both x+y, or both width+height. Does \
             NOT rename the child file on disk when new_file is given — it only repoints \
             the reference; the file itself must already exist at that path. Use move_sheet_file \
             to rename or move the file with every reference to it.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string" },
                    "sheet_name": { "type": "string", "description": "Current Sheetname to look up" },
                    "new_name": { "type": "string" },
                    "new_file": { "type": "string", "description": "Existing .kicad_sch file to point the sheet at, relative to the folder of `schematic`" },
                    "x": { "type": "number" }, "y": { "type": "number" },
                    "width": { "type": "number", "exclusiveMinimum": 0 }, "height": { "type": "number", "exclusiveMinimum": 0 },
                    "project_name": { "type": "string", "description": PROJECT_NAME_DESC }
                },
                "required": ["schematic", "sheet_name"]
            }),
            |args, ctx| async move { handle_edit_sheet(args, ctx).await }
        ),
        tool!(
            "move_sheet",
            "Reposition a sheet on the parent canvas without touching any other field.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string" },
                    "sheet_name": { "type": "string" },
                    "x": { "type": "number" }, "y": { "type": "number" }
                },
                "required": ["schematic", "sheet_name", "x", "y"]
            }),
            |args, ctx| async move { handle_move_sheet(args, ctx).await }
        ),
        tool!(
            "move_sheet_file",
            "Move or rename a child sheet's .kicad_sch file and update everything in the \
             project that names it: every sheet that places it, the sheets it places itself \
             (their paths are relative to it), and the board's sheetfile entries. Creates \
             missing folders, refuses to overwrite a file, and undoes everything if a step \
             fails. Refuses while KiCad has the schematic open, or the board when that needs \
             a change; close them first. Does not move the sheet's box on the page (move_sheet) \
             or rename the root sheet (rename_project). Use dry_run first.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the sheet file to move" },
                    "new_file": { "type": "string", "description": "New path with filename, relative to the project folder (or absolute, inside it), e.g. 'sheets/power.kicad_sch'. Giving the current path moves nothing and only brings outdated board entries for this sheet up to date." },
                    "dry_run": { "type": "boolean", "description": "Report the planned changes, and in blocked_by anything that would refuse them, without touching anything. Default false.", "default": false }
                },
                "required": ["schematic", "new_file"]
            }),
            |args, ctx| async move { handle_move_sheet_file(args, ctx).await }
        )
        .with_board_access(crate::tools::BoardAccess::ClosedBoardOnly),
        tool!(
            "delete_sheet",
            "Remove a sheet reference from the parent schematic. Does NOT delete the child \
             .kicad_sch file on disk. When other sheets still place that file, its symbols \
             drop the deleted sheet's instance path. Remaining sheets' page numbers may now \
             have a gap — call renumber_sheet_pages afterward if that matters.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string" },
                    "sheet_name": { "type": "string" }
                },
                "required": ["schematic", "sheet_name"]
            }),
            |args, ctx| async move { handle_delete_sheet(args, ctx).await }
        ),
        tool!(
            "duplicate_sheet",
            "Copy an existing sheet and its child .kicad_sch file under a new name/file, \
             offset slightly so the new sheet box doesn't overlap the source. The copy gets \
             its own internal schematic UUID and its symbols' hierarchical instance paths \
             are patched for the new sheet — it is a fully independent sub-circuit, not a \
             live-linked reuse (for that, use add_hierarchical_sheet pointed at the existing file).",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string" },
                    "source_sheet_name": { "type": "string" },
                    "new_sheet_name": { "type": "string" },
                    "new_file": { "type": "string", "description": "Filename for the copy, resolved relative to the parent's directory. Must not already exist." },
                    "project_name": { "type": "string", "description": PLACED_PROJECT_NAME_DESC }
                },
                "required": ["schematic", "source_sheet_name", "new_sheet_name", "new_file"]
            }),
            |args, ctx| async move { handle_duplicate_sheet(args, ctx).await }
        ),
        tool!(
            "get_sheet_hierarchy",
            "Recursively walk the sheet tree starting from a schematic file, returning \
             nested JSON: each sheet's name/file/uuid/position/size/page/pins plus its own \
             children. Handles missing child files and reference cycles gracefully instead \
             of failing.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Root schematic to start from" },
                    "project_name": { "type": "string", "description": PROJECT_NAME_DESC }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_get_sheet_hierarchy(args, ctx).await }
        ),
        tool!(
            "renumber_sheet_pages",
            "Walk the whole sheet tree from a root schematic and reassign sequential page \
             numbers (2, 3, 4, ... — page 1 is always the root and is left untouched) in \
             depth-first order. Fixes gaps left by delete_sheet/duplicate_sheet. Only \
             touches files whose page numbers actually changed.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Root schematic to start from" },
                    "project_name": { "type": "string", "description": PROJECT_NAME_DESC }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_renumber_sheet_pages(args, ctx).await }
        ),
        tool!(
            "import_sheet_pins",
            "Scan the child sheet's hierarchical_labels and auto-generate matching pins on \
             the parent sheet block, skipping names that already have a pin. This is the \
             primary, expected way sheet pins get created — mirrors KiCAD's own 'Import Sheet \
             Pins' command rather than pairing every pin to a label by hand. New pins are \
             placed along one edge of the sheet box, stacked below any existing pins.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Path to the parent .kicad_sch file" },
                    "sheet_name": { "type": "string" },
                    "side": { "type": "string", "enum": ["right", "left", "top", "bottom"], "description": "Which edge to place new pins on; new pins stack down a left/right edge and along a top/bottom one, below the pins already on that edge. Sets each pin's rotation, which is what KiCad reads the edge from. An import that would not fit on the named edge is refused entire and writes nothing, because KiCad clamps a pin placed past a corner back onto the box. Default: 'right'" }
                },
                "required": ["schematic", "sheet_name"]
            }),
            |args, ctx| async move { handle_import_sheet_pins(args, ctx).await }
        ),
        tool!(
            "add_sheet_pin",
            "Manually add a single pin to an existing sheet block. Prefer import_sheet_pins \
             for the common case; use this when a hierarchical_label hasn't been written yet \
             or a pin needs to exist ahead of the label. Pass 'side' to put the pin on the \
             top or bottom edge; without it the pin is written on the right edge as before.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string" },
                    "sheet_name": { "type": "string" },
                    "pin_name": { "type": "string" },
                    "pin_type": { "type": "string", "enum": ALLOWED_PIN_TYPES },
                    "x": { "type": "number" }, "y": { "type": "number" },
                    "side": { "type": "string", "enum": ["right", "left", "top", "bottom"], "description": SHEET_PIN_SIDE_DESC }
                },
                "required": ["schematic", "sheet_name", "pin_name", "pin_type", "x", "y"]
            }),
            |args, ctx| async move { handle_add_sheet_pin(args, ctx).await }
        ),
        tool!(
            "edit_sheet_pin",
            "Rename a sheet pin, change its electrical type, move it, or move it to a \
             different edge of the sheet box. Provide at least one of: new_name, pin_type, \
             side, or both x+y.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string" },
                    "sheet_name": { "type": "string" },
                    "pin_name": { "type": "string", "description": "Current pin name to look up" },
                    "new_name": { "type": "string" },
                    "pin_type": { "type": "string", "enum": ALLOWED_PIN_TYPES },
                    "x": { "type": "number" }, "y": { "type": "number" },
                    "side": { "type": "string", "enum": ["right", "left", "top", "bottom"], "description": SHEET_PIN_SIDE_DESC }
                },
                "required": ["schematic", "sheet_name", "pin_name"]
            }),
            |args, ctx| async move { handle_edit_sheet_pin(args, ctx).await }
        ),
        tool!(
            "delete_sheet_pin",
            "Remove a single pin from a sheet without touching the rest of the sheet. \
             Deletes nothing else, and reports what the pin leaves behind: wires and \
             buses that now end on nothing (dangling_wires), labels that sat on the pin \
             (unconnected_labels), and whether the child sheet still has a hierarchical \
             label of that name (child_sheet).",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string" },
                    "sheet_name": { "type": "string" },
                    "pin_name": { "type": "string" }
                },
                "required": ["schematic", "sheet_name", "pin_name"]
            }),
            |args, ctx| async move { handle_delete_sheet_pin(args, ctx).await }
        ),
        tool!(
            "validate_sheet_pins",
            "Read-only. Walk the whole sheet tree from a root schematic and report \
             hierarchical_labels with no matching parent sheet pin, and sheet pins with no \
             matching child hierarchical_label. Also reports stored pin positions that disagree \
             with their rotation-selected sheet edge, including positions past a corner. \
             Does not modify anything — use as a pre-ERC \
             sanity check or to catch drift after manual edits.",
            json!({
                "type": "object",
                "properties": {
                    "schematic": { "type": "string", "description": "Root schematic to start from" }
                },
                "required": ["schematic"]
            }),
            |args, ctx| async move { handle_validate_sheet_pins(args, ctx).await }
        ),
    ]
}

pub(crate) async fn handle_create_schematic(
    args: &serde_json::Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let path = get_path(args, "path")?;
    let size = opt_str(args, "size").unwrap_or("A4").to_string();
    let portrait = args["portrait"].as_bool().unwrap_or(false);
    let (w, h) = match paper_dimensions(&size) {
        Ok(dims) => dims,
        Err(e) => return Ok(e),
    };
    let (width_mm, height_mm) = if portrait { (h, w) } else { (w, h) };

    // Build a minimal valid schematic and save via cse's atomic writer.
    let template = crate::tools::blank_schematic_template_with_paper(&size, portrait);
    // Write the template then immediately load/save through cse so the file
    // is normalised to cse's writer output format.
    write_new_atomic(&path, &template)?;
    let sch = cse::Schematic::load(&path)?;
    sch.overwrite()?;
    Ok(CallToolResult::json(&json!({
        "created": path.display().to_string(),
        "size": size,
        "portrait": portrait,
        "width_mm": width_mm,
        "height_mm": height_mm
    })))
}

/// Paper sizes KiCad accepts in a `(paper …)` node, with their landscape
/// dimensions in mm — reported back so the caller can sanity-check the layout
/// against the frame instead of discovering the overflow at print time.
const PAPER_SIZES: &[(&str, f64, f64)] = &[
    ("A0", 1189.0, 841.0),
    ("A1", 841.0, 594.0),
    ("A2", 594.0, 420.0),
    ("A3", 420.0, 297.0),
    ("A4", 297.0, 210.0),
    ("A5", 210.0, 148.0),
    ("A", 279.4, 215.9),
    ("B", 431.8, 279.4),
    ("C", 558.8, 431.8),
    ("D", 863.6, 558.8),
    ("E", 1117.6, 863.6),
    ("USLetter", 279.4, 215.9),
    ("USLegal", 355.6, 215.9),
    ("USLedger", 431.8, 279.4),
];

/// Landscape width and height of a named paper size, or the `invalid_argument`
/// refusal naming every size that would have worked.
fn paper_dimensions(size: &str) -> Result<(f64, f64), CallToolResult> {
    match PAPER_SIZES.iter().find(|(n, _, _)| *n == size) {
        Some(&(_, w, h)) => Ok((w, h)),
        None => {
            let valid = PAPER_SIZES
                .iter()
                .map(|(n, _, _)| *n)
                .collect::<Vec<_>>()
                .join(", ");
            Err(CallToolResult::error_kind(
                crate::mcp::error::ToolErrorKind::InvalidArgument {
                    field: "size".into(),
                    reason: format!("unknown paper size '{size}'; valid: {valid}"),
                },
                format!("Argument 'size' is invalid: unknown paper size '{size}'; valid: {valid}"),
            ))
        }
    }
}

async fn handle_set_page(
    args: &serde_json::Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let size = match require_str(args, "size") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let portrait = args["portrait"].as_bool().unwrap_or(false);

    let dims = match paper_dimensions(&size) {
        Ok(dims) => dims,
        Err(e) => return Ok(e),
    };
    let (w, h) = if portrait { (dims.1, dims.0) } else { dims };

    let node = if portrait {
        format!("(paper \"{size}\" portrait)")
    } else {
        format!("(paper \"{size}\")")
    };

    let mut content = read_consistent(&sch_path)?;
    let expected = content.clone();
    match content.find("(paper ") {
        Some(start) => {
            let end = start
                + content[start..]
                    .find(')')
                    .map(|p| p + 1)
                    .unwrap_or(content.len() - start);
            content.replace_range(start..end, &node);
        }
        None => {
            // A freshly created blank sheet has no paper node; it belongs in
            // the header, right after the uuid.
            let anchor = content
                .find("(uuid ")
                .and_then(|p| content[p..].find(')').map(|q| p + q + 1))
                .unwrap_or_else(|| content.find('\n').map(|p| p + 1).unwrap_or(0));
            let inserted = format!("\n  {node}");
            let inserted = with_line_endings_of(&content, &inserted);
            content.insert_str(anchor, &inserted);
        }
    }
    write_atomic_if_unchanged(&sch_path, &expected, &content)?;

    Ok(CallToolResult::json(&json!({
        "size": size,
        "portrait": portrait,
        "width_mm": w,
        "height_mm": h
    })))
}

// ─── Shared helpers ─────────────────────────────────────────────────────────

pub(crate) const MAX_HIERARCHY_DEPTH: usize = 20;
const ALLOWED_PIN_TYPES: &[&str] = &["input", "output", "bidirectional", "tri_state", "passive"];
const SHEET_PIN_SPACING_MM: f64 = 2.54;

/// Slack for turning a coordinate into a slot index.
///
/// Both directions of the conversion divide by the spacing, and neither the
/// spacing nor a span subtraction is exact in binary. A thousandth of the
/// nanometre KiCad stores a coordinate in is far below anything a file can
/// express and far above the error the division introduces.
const SLOT_EPSILON: f64 = 1e-9;
const SHEET_PIN_SIDE_DESC: &str =
    "Which edge of the sheet box the pin sits on. This is what KiCad reads the pin's \
     orientation from (right 0°, top 90°, left 180°, bottom 270°); it is not \
     inferred from the position. When given, the position must already be on that edge or \
     the call is refused, because KiCad would otherwise move the pin to the named edge on \
     load. Default: 'right', which is what these tools have always written.";

const PROJECT_NAME_DESC: &str =
    "Project name key for instance entries. Default: the project that owns the schematic, or the \
     schematic file's stem when none does";
const PLACED_PROJECT_NAME_DESC: &str = "Project name key for instance entries. Default: the \
     project that owns the schematic, or the schematic file's stem when none does. A name \
     other than the owning project's is refused";

fn validate_pin_type(pin_type: &str) -> Result<(), CallToolResult> {
    if ALLOWED_PIN_TYPES.contains(&pin_type) {
        Ok(())
    } else {
        Err(CallToolResult::error(format!(
            "Invalid pin_type '{}' — must be one of: {}",
            pin_type,
            ALLOWED_PIN_TYPES.join(", ")
        )))
    }
}

/// The four sheet-box edges a pin may sit on, in the order the schema lists them.
const SHEET_PIN_SIDES: &[&str] = &["right", "left", "top", "bottom"];

/// One nanometre in millimetres — KiCad's own schematic resolution, and so the
/// most a pin position may differ from an edge before it is a different point.
const SHEET_PIN_EDGE_TOLERANCE_MM: f64 = 1e-6;

/// The rotation KiCad reads as "this pin is on that edge".
///
/// KiCad does not derive a sheet pin's edge from its position: the rotation in
/// the pin's `at` selects the edge, and a pin whose position sits on a
/// different one is *relocated* on load. So the rotation is the side, and
/// writing the wrong one produces a file that stops describing what the editor
/// shows.
fn rotation_for_sheet_pin_side(side: &str) -> Option<f64> {
    match side {
        "right" => Some(0.0),
        "top" => Some(90.0),
        "left" => Some(180.0),
        "bottom" => Some(270.0),
        _ => None,
    }
}

/// Inverse of [`rotation_for_sheet_pin_side`], so a response can name the side
/// the written pin actually carries instead of echoing the requested one.
/// `None` for a rotation KiCad does not map to an edge.
fn sheet_pin_side_for_rotation(rotation: Option<f64>) -> Option<&'static str> {
    let rotation = rotation?;
    SHEET_PIN_SIDES
        .iter()
        .copied()
        .find(|side| rotation_for_sheet_pin_side(side) == Some(rotation))
}

/// Accept a `side` argument, returning the rotation it selects.
fn sheet_pin_rotation_for(side: &str) -> Result<f64, CallToolResult> {
    rotation_for_sheet_pin_side(side).ok_or_else(|| {
        invalid_arg(
            "side",
            &format!(
                "'{}' is not a sheet edge — must be one of: {}",
                side,
                SHEET_PIN_SIDES.join(", ")
            ),
        )
    })
}

/// A sheet block's box: top-left corner plus size, in schematic millimetres.
#[derive(Clone, Copy)]
struct SheetBox {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl SheetBox {
    fn of(sheet: &cse::Sheet) -> Self {
        let (x, y) = sheet.position();
        SheetBox {
            x,
            y,
            width: sheet.width,
            height: sheet.height,
        }
    }

    /// The edge `side` names, or `None` for a name that is not one.
    fn edge(&self, side: &str) -> Option<SheetEdge> {
        let (axis, coordinate) = match side {
            "right" => ("x", self.x + self.width),
            "left" => ("x", self.x),
            "top" => ("y", self.y),
            "bottom" => ("y", self.y + self.height),
            _ => return None,
        };
        let (span_axis, span_start, span_end) = if axis == "x" {
            ("y", self.y, self.y + self.height)
        } else {
            ("x", self.x, self.x + self.width)
        };
        Some(SheetEdge {
            axis,
            coordinate,
            span_axis,
            span_start,
            span_end,
        })
    }
}

/// One edge of a sheet box: the axis a pin on it is pinned to and the
/// coordinate it must hold there, plus how far the edge runs along the other
/// axis. KiCad constrains a pin on both — a position past a corner is clamped
/// to that corner, corners themselves included.
struct SheetEdge {
    axis: &'static str,
    coordinate: f64,
    span_axis: &'static str,
    span_start: f64,
    span_end: f64,
}

/// Refuse a position that is not on the edge the caller named.
///
/// KiCad would accept the write and then move the pin to the edge the rotation
/// selects, leaving the tool reporting a position the editor does not use. A
/// refusal at Konnect's boundary is the only point at which the caller still
/// learns that the request cannot be carried out.
fn ensure_pin_is_on_sheet_edge(
    sheet_box: SheetBox,
    sheet_name: &str,
    side: &str,
    x: f64,
    y: f64,
) -> Result<(), CallToolResult> {
    let Some(edge) = sheet_box.edge(side) else {
        return Ok(());
    };
    let coordinate_on = |axis: &str| if axis == "x" { x } else { y };

    let axis = edge.axis;
    let actual = coordinate_on(axis);
    let expected = edge.coordinate;
    if (actual - expected).abs() > SHEET_PIN_EDGE_TOLERANCE_MM {
        return Err(invalid_arg(
            axis,
            &format!(
                "{axis} = {actual} is not on the '{side}' edge of sheet '{sheet_name}', which is \
                 {axis} = {expected}. KiCad relocates a sheet pin whose position and side \
                 disagree, so the pin would not stay where this call puts it"
            ),
        ));
    }

    // On the right line but past the end of it: KiCad pulls the pin back to the
    // corner, which is the same failure one axis over.
    let span_axis = edge.span_axis;
    let along = coordinate_on(span_axis);
    let (start, end) = (edge.span_start, edge.span_end);
    if along < start - SHEET_PIN_EDGE_TOLERANCE_MM || along > end + SHEET_PIN_EDGE_TOLERANCE_MM {
        return Err(invalid_arg(
            span_axis,
            &format!(
                "{span_axis} = {along} is past the end of the '{side}' edge of sheet \
                 '{sheet_name}', which runs from {span_axis} = {start} to {end}. KiCad clamps a \
                 sheet pin to the nearest corner rather than leaving it off the box, so the pin \
                 would not stay where this call puts it"
            ),
        ));
    }
    Ok(())
}

/// Refuse a whole import that would run an edge past its corner.
///
/// `import_sheet_pins` derives every position itself, so the caller cannot see
/// the overflow in its own arguments the way `add_sheet_pin`'s caller can. The
/// message therefore has to say how many pins the edge holds and how far down it
/// is already filled, and that nothing was written — the import is refused entire.
///
/// `filled_through` is a slot, not a pin count: an edge holding two pins in slots
/// 1 and 3 is filled through slot 3, and saying it "carries 2" would leave the
/// reader unable to work out why the import ran out of room.
/// How many 2.54 mm slots an edge has room for, counting from the corner.
///
/// Both the refusal below and `import_sheet_pins` need this number, and they
/// have to agree: the import decides a pin is off the edge by it, and the
/// refusal tells the caller how many the edge holds. Two copies of the
/// expression could drift into saying different things about the same edge.
fn sheet_pin_edge_capacity(sheet_box: SheetBox, side: &str) -> usize {
    sheet_box
        .edge(side)
        .map(|edge| {
            // The span is a subtraction, so an edge that is an exact number of
            // slots long rarely divides to an exact integer: a 5.08 mm edge at
            // y = 50 measures 5.079999999999998, and an untoleranced floor()
            // calls it one slot instead of two. That undercount is not cosmetic
            // — it decides which pins count as being on the edge at all, so it
            // strands a valid last-slot pin and lets an import write over it.
            (((edge.span_end - edge.span_start) / SHEET_PIN_SPACING_MM) + SLOT_EPSILON).floor()
                as usize
        })
        .unwrap_or(0)
}

fn sheet_pin_edge_is_full(
    sheet_box: SheetBox,
    sheet_name: &str,
    side: &str,
    filled_through: usize,
    free_below: usize,
    first_that_did_not_fit: &str,
) -> CallToolResult {
    let capacity = sheet_pin_edge_capacity(sheet_box, side);
    // One pin parked at the far end fills the edge "through" its slot while
    // leaving the slots before it empty. Telling that caller to enlarge the
    // sheet sends them to the wrong remedy, so the gap is named instead.
    let gaps = if free_below > 0 {
        format!(
            " {free_below} slot(s) before it are empty, but an import continues after the \
             furthest pin rather than filling gaps, so moving or deleting the outlying pin is \
             the smaller fix here."
        )
    } else {
        String::new()
    };
    // An edge with nothing on it is not "filled through slot 0".
    let filled = if filled_through == 0 {
        "is empty".to_string()
    } else {
        format!("is already filled through slot {filled_through}")
    };
    CallToolResult::error(format!(
        "The '{side}' edge of sheet '{sheet_name}' holds {capacity} sheet pins at \
         {SHEET_PIN_SPACING_MM} mm apart and {filled}, \
         so '{first_that_did_not_fit}' \
         and everything after it would be placed past a corner. KiCad clamps such a pin back onto \
         the box, piling the overflow on the corner instead of leaving it where it was written, \
         so the import is refused entire and nothing was written.{gaps} Enlarge the sheet with \
         edit_sheet, or import onto more than one side."
    ))
}

fn parent_dir(sch_path: &Path) -> PathBuf {
    sch_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
fn create_blank_schematic(path: &Path) -> anyhow::Result<()> {
    let template = crate::tools::blank_schematic_template();
    konnect_sexp::writer::write_new_atomic(path, &template)?;
    // Round-trip through cse so the file is normalised to its writer's format,
    // matching the existing `create_schematic` tool's behavior.
    let sch = cse::Schematic::load(path)?;
    sch.overwrite()?;
    Ok(())
}

fn next_free_page(parent: &cse::Schematic, project_name: &str) -> u32 {
    let mut max_page: u32 = 1; // page 1 is always the root sheet
    for sheet in parent.sheets.iter() {
        if let Some(p) = sheet.page(project_name) {
            if let Ok(n) = p.parse::<u32>() {
                max_page = max_page.max(n);
            }
        }
    }
    max_page + 1
}

fn sheet_json(sheet: &cse::Sheet, project_name: &str) -> Value {
    let (x, y) = sheet.position();
    json!({
        "name": sheet.name(),
        "file": sheet.file(),
        "uuid": sheet.uuid,
        "x": x,
        "y": y,
        "width": sheet.width,
        "height": sheet.height,
        "page": sheet.page(project_name),
        "pins": sheet.pins.iter().map(|p| {
            let (px, py) = p.position();
            json!({ "name": p.name, "pin_type": p.pin_type, "x": px, "y": py })
        }).collect::<Vec<_>>()
    })
}

fn ensure_source_root_uuid(source: &str) -> anyhow::Result<(String, String)> {
    let tree = parse_sexp(source)?;
    if let Some(uuid) = tree.find_str("uuid") {
        return Ok((source.to_owned(), uuid.to_owned()));
    }
    let uuid = konnect_sexp::writer::new_uuid();
    let children = konnect_sexp::writer::find_direct_child_blocks(source, "kicad_sch");
    let anchor = children
        .iter()
        .find_map(|(start, end)| {
            let node = parse_sexp(&source[*start..*end]).ok()?;
            (!matches!(
                node.head(),
                Some("version" | "generator" | "generator_version")
            ))
            .then_some(*start)
        })
        .ok_or_else(|| anyhow::anyhow!("parent schematic has no UUID insertion anchor"))?;
    let line_start = source[..anchor]
        .rfind('\n')
        .map_or(anchor, |newline| newline + 1);
    let indent = &source[line_start..anchor];
    if !indent.chars().all(char::is_whitespace) {
        anyhow::bail!("parent schematic metadata is not line-oriented");
    }
    let replacement = format!("{indent}(uuid \"{uuid}\")\n");
    let updated = konnect_sexp::writer::apply_edits(
        source.to_owned(),
        vec![konnect_sexp::writer::SexpEdit::insert(
            line_start,
            replacement,
        )],
    );
    Ok((updated, uuid))
}

/// Ensure the root schematic carries the canonical hierarchy footer KiCad
/// writes for a page-one root.  Without these records Eeschema repairs the
/// file on open, even when every hierarchical sheet block is otherwise valid.
fn ensure_hierarchy_root_footer(source: &str) -> anyhow::Result<String> {
    fn direct_child(source: &str, wanted: &str) -> Option<(usize, usize)> {
        konnect_sexp::writer::find_direct_child_blocks(source, "kicad_sch")
            .into_iter()
            .find(|(start, end)| {
                parse_sexp(&source[*start..*end])
                    .ok()
                    .and_then(|node| node.head().map(str::to_owned))
                    .as_deref()
                    == Some(wanted)
            })
    }

    fn line_start(source: &str, offset: usize) -> usize {
        source[..offset]
            .rfind('\n')
            .map_or(offset, |newline| newline + 1)
    }

    fn root_close_line(source: &str) -> anyhow::Result<usize> {
        let root_start = konnect_sexp::writer::find_block_starts(source, "kicad_sch")
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("schematic has no kicad_sch root"))?;
        let (_, root_end) = konnect_sexp::writer::find_balanced_block(source, root_start)
            .ok_or_else(|| anyhow::anyhow!("schematic root is not balanced"))?;
        Ok(line_start(source, root_end - 1))
    }

    let mut updated = source.to_owned();
    if direct_child(&updated, "sheet_instances").is_none() {
        let anchor = direct_child(&updated, "embedded_fonts")
            .map(|(start, _)| line_start(&updated, start))
            .map(Ok)
            .unwrap_or_else(|| root_close_line(&updated))?;
        let footer = with_line_endings_of(
            source,
            "  (sheet_instances\n    (path \"/\"\n      (page \"1\")\n    )\n  )\n",
        );
        updated.insert_str(anchor, &footer);
    }
    if direct_child(&updated, "embedded_fonts").is_none() {
        let anchor = root_close_line(&updated)?;
        updated.insert_str(
            anchor,
            &with_line_endings_of(source, "  (embedded_fonts no)\n"),
        );
    }
    Ok(updated)
}

/// Give every item in a duplicated document its own UUID.
///
/// `duplicate_sheet` rewrote only the root `(uuid ...)`. Every nested item —
/// text, symbols, wires, labels, sheet pins — arrived in the copy still
/// carrying the source's UUID, so two sheets claimed the same identities and
/// anything resolving by UUID picks one of them arbitrarily.
///
/// Replacements are applied per quoted string rather than by substring, and a
/// string is remapped segment by segment, so an instance `(path "/a/b")` that
/// names a renamed item follows it instead of dangling. Matching whole segments
/// also keeps short non-UUID identifiers, which fixtures and project names use,
/// from being rewritten where they merely occur inside another word.
fn regenerate_item_uuids(source: &str) -> String {
    const DECLARATION: &str = "(uuid \"";

    let mut mapping: HashMap<&str, String> = HashMap::new();
    let mut rest = source;
    while let Some(at) = rest.find(DECLARATION) {
        let body = &rest[at + DECLARATION.len()..];
        let Some(end) = body.find('"') else { break };
        let declared = &body[..end];
        if !declared.is_empty() {
            mapping
                .entry(declared)
                .or_insert_with(|| uuid::Uuid::new_v4().to_string());
        }
        rest = &body[end..];
    }
    if mapping.is_empty() {
        return source.to_owned();
    }

    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(at) = rest.find('"') {
        out.push_str(&rest[..=at]);
        let body = &rest[at + 1..];
        let mut end = None;
        let mut escaped = false;
        for (index, ch) in body.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => {
                    end = Some(index);
                    break;
                }
                _ => {}
            }
        }
        let Some(end) = end else {
            rest = body;
            break;
        };
        out.push_str(&remap_uuid_string(&body[..end], &mapping));
        out.push('"');
        rest = &body[end + 1..];
    }
    out.push_str(rest);
    out
}

/// Remap a quoted string: either the whole value, or each `/`-separated segment
/// of an instance path.
fn remap_uuid_string(value: &str, mapping: &HashMap<&str, String>) -> String {
    if let Some(replacement) = mapping.get(value) {
        return replacement.clone();
    }
    if !value.contains('/') {
        return value.to_owned();
    }
    value
        .split('/')
        .map(|segment| {
            mapping
                .get(segment)
                .map_or(segment, |replacement| replacement.as_str())
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn replace_source_root_uuid(source: &str, uuid: &str) -> anyhow::Result<String> {
    let children = konnect_sexp::writer::find_direct_child_blocks(source, "kicad_sch");
    let range = children.iter().find_map(|(start, end)| {
        parse_sexp(&source[*start..*end])
            .ok()
            .is_some_and(|node| node.head() == Some("uuid"))
            .then_some((*start, *end))
    });
    if let Some((start, end)) = range {
        return Ok(konnect_sexp::writer::apply_edits(
            source.to_owned(),
            vec![konnect_sexp::writer::SexpEdit::replace(
                start,
                end,
                format!("(uuid \"{uuid}\")"),
            )],
        ));
    }
    let (with_uuid, generated) = ensure_source_root_uuid(source)?;
    replace_source_root_uuid(&with_uuid, uuid)
        .or_else(|_| anyhow::bail!("could not replace newly inserted schematic UUID {generated}"))
}

#[derive(Debug)]
enum SheetMutationIntent {
    Present {
        uuid: String,
        expected: cse::sexp::SexpNode,
    },
    Absent {
        uuid: String,
    },
}

fn verify_sheet_mutation(
    schematic: &cse::Schematic,
    intent: &SheetMutationIntent,
    phase: &str,
) -> Result<(), String> {
    let uuid = match intent {
        SheetMutationIntent::Present { uuid, .. } | SheetMutationIntent::Absent { uuid } => uuid,
    };
    let matching: Vec<_> = schematic
        .sheets
        .iter()
        .filter(|sheet| sheet.uuid == *uuid)
        .collect();
    match intent {
        SheetMutationIntent::Present { expected, .. } => {
            if matching.len() != 1 {
                return Err(format!(
                    "{phase} result contains {} sheet items with UUID {uuid}; expected exactly one",
                    matching.len()
                ));
            }
            if &matching[0].to_sexp() != expected {
                return Err(format!(
                    "{phase} sheet UUID {uuid} differs from the edited intent"
                ));
            }
        }
        SheetMutationIntent::Absent { .. } if !matching.is_empty() => {
            return Err(format!(
                "{phase} result still contains {} sheet items with deleted UUID {uuid}",
                matching.len()
            ));
        }
        SheetMutationIntent::Absent { .. } => {}
    }
    Ok(())
}

fn sheet_precommit_refusal(path: &Path, reason: impl Into<String>) -> CallToolResult {
    let reason = reason.into();
    CallToolResult::error_kind(
        ToolErrorKind::StaleTarget {
            target: path.display().to_string(),
            reason: reason.clone(),
        },
        format!("Prospective hierarchy validation failed; nothing was written. {reason}"),
    )
}

#[cfg(test)]
enum HierarchyProspectiveFault {
    Replace { from: String, to: String },
    RestoreDeletedSheet(String),
}

#[cfg(test)]
thread_local! {
    /// One-shot corruption of a prospective hierarchy result. Tests use it to
    /// reproduce the wrong-bytes writer failure through a real handler.
    static HIERARCHY_PROSPECTIVE_FAULT: std::cell::RefCell<Option<HierarchyProspectiveFault>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn apply_hierarchy_prospective_fault(source: String) -> String {
    HIERARCHY_PROSPECTIVE_FAULT.with(|fault| {
        let Some(fault) = fault.borrow_mut().take() else {
            return source;
        };
        match fault {
            HierarchyProspectiveFault::Replace { from, to } => {
                assert!(
                    source.contains(&from),
                    "prospective hierarchy fault anchor was not present: {from}"
                );
                source.replacen(&from, &to, 1)
            }
            HierarchyProspectiveFault::RestoreDeletedSheet(sheet) => {
                let closing = source
                    .rfind("\n)")
                    .expect("prospective schematic has a root closing line");
                let mut corrupted = source;
                corrupted.insert_str(closing, &format!("\n{sheet}"));
                corrupted
            }
        }
    })
}

/// Commit `command`, together with any `children`, after validating the
/// exact prospective text, then independently verify the saved document.
fn commit_verified_sheet_mutation(
    path: &Path,
    before: &str,
    command: &SchematicCommand,
    intent: &SheetMutationIntent,
    operation: &str,
    children: Vec<FileTransition>,
) -> anyhow::Result<Option<CallToolResult>> {
    let (prepared, _) = prepare_command(path, before, command)?;
    let prospective_source = prepared.clone();
    #[cfg(test)]
    let prospective_source = apply_hierarchy_prospective_fault(prospective_source);
    let prospective = match cse::Schematic::from_source(path, prospective_source) {
        Ok(schematic) => schematic,
        Err(error) => {
            return Ok(Some(sheet_precommit_refusal(
                path,
                format!("prospective schematic is not readable: {error}"),
            )))
        }
    };
    if let Err(reason) = verify_sheet_mutation(&prospective, intent, "prospective") {
        return Ok(Some(sheet_precommit_refusal(path, reason)));
    }

    if children.is_empty() {
        commit_command(path, command)?;
    } else {
        let mut transitions = children;
        transitions.push(FileTransition::replace(path, before.to_owned(), prepared));
        commit_file_transaction(
            transaction_folder(&parent_dir(path), &transitions),
            transitions,
        )?;
    }
    let committed = match cse::Schematic::load(path) {
        Ok(schematic) => schematic,
        Err(error) => {
            return Ok(Some(super::mutation_outcome_uncertain(
                path,
                operation,
                format!("The committed schematic could not be loaded: {error}"),
            )))
        }
    };
    if let Err(reason) = verify_sheet_mutation(&committed, intent, "post-commit") {
        return Ok(Some(super::mutation_outcome_uncertain(
            path, operation, reason,
        )));
    }
    Ok(None)
}

/// Commit one edited sheet item after validating the exact prospective text,
/// then independently verify the saved document.
fn commit_edited_sheet_item(
    path: &Path,
    before: &str,
    edited: &cse::Schematic,
    uuid: &str,
    label: &str,
    children: Vec<FileTransition>,
) -> anyhow::Result<Option<CallToolResult>> {
    let command = SchematicCommand::replace_item_from_document(
        before,
        &edited.to_source(),
        ItemId::new(uuid)?,
        label,
    )?;
    let intended = edited
        .sheets
        .by_uuid(uuid)
        .ok_or_else(|| anyhow::anyhow!("edited {label} result has no sheet UUID {uuid}"))?;
    let intent = SheetMutationIntent::Present {
        uuid: uuid.to_owned(),
        expected: intended.to_sexp(),
    };
    commit_verified_sheet_mutation(path, before, &command, &intent, label, children)
}

/// Read one sheet pin back off the file a write has just committed, so a
/// response can describe the pin that was *saved* rather than the request that
/// produced it.
///
/// The two are not interchangeable. The schematic writer holds six decimal
/// places, so a finer position reaches the file rounded and a response that
/// restated its arguments would name a position no reader will ever see. More
/// to the point, `side` exists precisely because a sheet pin does not always
/// end up where the caller put it — a response that echoes the request cannot
/// report that, which would leave the argument unable to prevent the failure it
/// was added for.
fn read_back_sheet_pin(
    path: &Path,
    sheet_name: &str,
    pin_name: &str,
) -> anyhow::Result<cse::SheetPin> {
    let saved = cse::Schematic::load(path)?;
    let sheet = saved.sheets.by_name(sheet_name).ok_or_else(|| {
        anyhow::anyhow!("sheet '{sheet_name}' is not in the schematic that was just written")
    })?;
    sheet.pin_by_name(pin_name).cloned().ok_or_else(|| {
        anyhow::anyhow!(
            "pin '{pin_name}' is not on sheet '{sheet_name}' in the schematic that was just \
             written"
        )
    })
}

/// Where a sheet added to, or deleted from, a parent file sits in its project.
struct SheetParent {
    path: PathBuf,
    project_name: String,
    /// Every root sheet of the project with its UUID. `None` when one cannot
    /// be read, so what it places is unknown.
    roots: Option<Vec<(PathBuf, String)>>,
    /// The parent's hierarchy paths, which the sheets inside it key to.
    instance_paths: Vec<String>,
    /// Whether the parent is a root, which alone carries `sheet_instances`.
    is_root: bool,
}

impl SheetParent {
    /// The one path a new sheet keys to. A parent placed more than once would
    /// need a page and an instance per placement, which nothing writes yet.
    fn single_instance_path(&self, parent_path: &Path) -> Result<String, CallToolResult> {
        match self.instance_paths.as_slice() {
            [path] => Ok(path.clone()),
            paths => Err(invalid_arg(
                "schematic",
                &format!(
                    "'{}' is placed {} times in its hierarchy; adding a sheet inside a reused \
                     sheet is not supported",
                    parent_path.display(),
                    paths.len()
                ),
            )),
        }
    }

    /// Every hierarchy path the project's roots give `file`, or `None` when a
    /// sheet on the way cannot be read.
    fn live_paths_of(&self, file: &Path) -> Option<Vec<String>> {
        let mut live = Vec::new();
        for (root, uuid) in self.roots.as_ref()? {
            live.extend(super::sheet_file_instance_paths(root, uuid, file)?);
        }
        Some(live)
    }

    /// The first page number above every one the project's sheets use.
    fn next_page(&self) -> u32 {
        let mut files = BTreeSet::from([self.path.clone()]);
        for (root, _) in self.roots.iter().flatten() {
            files.extend(SheetsBelow::placing(root).files.into_keys());
        }
        files
            .iter()
            .filter_map(|file| cse::Schematic::load(file).ok())
            .flat_map(|schematic| {
                schematic
                    .sheets
                    .iter()
                    .flat_map(|sheet| sheet.instances.iter())
                    .filter(|instance| instance.project_name == self.project_name)
                    .filter_map(|instance| instance.page.parse::<u32>().ok())
                    .collect::<Vec<_>>()
            })
            .max()
            .unwrap_or(1)
            + 1
    }
}

/// Place `parent_path` in its project, as `validate_sheet_instance_state`
/// will: keyed from the owning project's root and named after it, so a sheet
/// nested in a child sheet is keyed through that sheet (#478). A project root
/// or a loose file is its own root. A `project_name` other than the owning
/// project's is refused, since symbols keyed to it would fail every later
/// write.
fn locate_sheet_parent(
    parent_path: &Path,
    parent_uuid: &str,
    project_name: Option<&str>,
) -> Result<SheetParent, CallToolResult> {
    // The parent's own UUID may be new, and not in its file yet.
    let with_uuids = |roots: Vec<PathBuf>| {
        roots
            .into_iter()
            .map(|root| {
                let uuid = if super::same_schematic_document(&root, parent_path) {
                    Some(parent_uuid.to_owned())
                } else {
                    super::root_sheet_uuid(&root)
                };
                uuid.map(|uuid| (root, uuid))
            })
            .collect::<Option<Vec<_>>>()
    };
    let own_root = |project_name: String, roots| SheetParent {
        path: parent_path.to_path_buf(),
        project_name,
        roots,
        instance_paths: vec![format!("/{parent_uuid}")],
        is_root: true,
    };
    let owned_by = |owner_name: String| {
        if project_name.is_some_and(|name| name != owner_name) {
            return Err(invalid_arg(
                "project_name",
                &format!(
                    "'{}' belongs to project '{owner_name}'; omit project_name or pass that name",
                    parent_path.display()
                ),
            ));
        }
        Ok(owner_name)
    };
    // A root needs no hierarchy walk, which would refuse one that predates
    // root UUIDs before this write could add it.
    let own_project = parent_path.with_extension("kicad_pro");
    if own_project.is_file() {
        let (roots, all_listed) = super::project_roots(&own_project);
        let roots = all_listed.then(|| with_uuids(roots)).flatten();
        return Ok(own_root(owned_by(project_name_for(parent_path))?, roots));
    }
    let owner = super::resolve_schematic_ownership(parent_path)
        .map_err(|error| error.into_tool_result())?;
    let Some(owner) = owner else {
        return Ok(own_root(
            project_name
                .map(str::to_owned)
                .unwrap_or_else(|| project_name_for(parent_path)),
            with_uuids(vec![parent_path.to_path_buf()]),
        ));
    };
    Ok(SheetParent {
        project_name: owned_by(project_name_for(&owner.project_file))?,
        path: parent_path.to_path_buf(),
        is_root: owner
            .roots
            .iter()
            .any(|root| super::same_schematic_document(root, parent_path)),
        roots: with_uuids(owner.roots),
        instance_paths: owner.instance_paths,
    })
}

/// What a child file's symbols, and the pages of the sheets in it, must record
/// for one project once a sheet naming it is added or removed.
enum ChildLink {
    /// Exactly these paths: the hierarchy was read in full, so any other path
    /// names a sheet that is gone.
    Exact(Vec<String>),
    /// These paths besides the recorded ones, which cannot be proven stale.
    Added(Vec<String>),
}

impl ChildLink {
    /// The child's replacement source and how many symbols it changes, or
    /// `None` when every symbol and sheet already records the wanted paths.
    /// Sheets that gain a path are numbered from `next_page`.
    fn prepare(
        &self,
        child_path: &Path,
        child_before: &str,
        project_name: &str,
        next_page: &mut u32,
        label: &str,
    ) -> Result<Option<(String, usize)>, konnect_sexp::SexpError> {
        let steps = match self {
            Self::Exact(_) => 1,
            Self::Added(paths) => paths.len(),
        };
        let mut source = child_before.to_owned();
        let mut changed = HashSet::new();
        for step in 0..steps {
            let command = match self {
                Self::Exact(paths) => {
                    SchematicCommand::set_symbol_instance_paths(&source, project_name, paths, label)
                }
                Self::Added(paths) => SchematicCommand::ensure_symbol_instance_path(
                    &source,
                    project_name,
                    &paths[step],
                    label,
                ),
            }?;
            if let Some(command) = command {
                source = prepare_command(child_path, &source, &command)?.0;
                changed.extend(command.changes.iter().map(|change| change.id.to_string()));
            }
        }
        let (Self::Exact(paths) | Self::Added(paths)) = self;
        if let Some(command) = SchematicCommand::set_sheet_page_paths(
            &source,
            project_name,
            paths,
            matches!(self, Self::Exact(_)),
            next_page,
            label,
        )? {
            source = prepare_command(child_path, &source, &command)?.0;
        }
        Ok((source != child_before).then_some((source, changed.len())))
    }

    /// `mutation_outcome_uncertain` when the committed child does not hold
    /// this link. An exact set must also be the one the project's hierarchy
    /// now gives the file, which is what later writes check.
    fn verify(
        &self,
        child_path: &Path,
        project_name: &str,
        operation: &str,
    ) -> Option<CallToolResult> {
        let reason = match read_consistent(child_path) {
            Err(error) => format!("the child file could not be read back: {error}"),
            Ok(committed) => match self.prepare(child_path, &committed, project_name, &mut 0, "readback") {
                Err(error) => format!("the child file's instances could not be read: {error}"),
                Ok(Some(_)) => format!(
                    "the child file's symbols and sheets do not record the expected instance paths for \
                     project '{project_name}'"
                ),
                Ok(None) => {
                    let Self::Exact(paths) = self else {
                        return None;
                    };
                    let mut wanted = paths.clone();
                    wanted.sort();
                    wanted.dedup();
                    match super::resolve_schematic_ownership(child_path) {
                        Ok(Some(owner)) if owner.instance_paths != wanted => format!(
                            "the project's hierarchy places the child at [{}], not at the \
                             recorded [{}]",
                            owner.instance_paths.join(", "),
                            wanted.join(", ")
                        ),
                        _ => return None,
                    }
                }
            },
        };
        Some(super::mutation_outcome_uncertain(
            child_path, operation, reason,
        ))
    }
}

/// One file whose symbols are re-keyed along with a sheet edit.
struct Relink {
    path: PathBuf,
    link: ChildLink,
    transition: FileTransition,
    changed: usize,
}

impl Relink {
    /// `None` when the file already records what `link` asks for.
    fn new(
        path: &Path,
        before: String,
        link: ChildLink,
        project_name: &str,
        next_page: &mut u32,
        label: &str,
    ) -> anyhow::Result<Option<Self>> {
        Ok(link
            .prepare(path, &before, project_name, next_page, label)?
            .map(|(after, changed)| Self {
                path: path.to_path_buf(),
                link,
                transition: FileTransition::replace(path, before, after),
                changed,
            }))
    }
}

/// The sheet files placed below one file: each with the sheet symbol UUID
/// chains (`/a/b`) that lead to it from there.
#[derive(Default)]
struct SheetsBelow {
    files: BTreeMap<PathBuf, Vec<String>>,
    /// Whether some sheet on the way could not be read.
    incomplete: bool,
}

impl SheetsBelow {
    fn of(path: &Path, schematic: &cse::Schematic) -> Self {
        let mut below = Self::default();
        below.collect(path, schematic, "", &mut Vec::new());
        below
    }

    /// The file itself, by the empty chain, and what is below it. Nothing
    /// when it cannot be read.
    fn placing(path: &Path) -> Self {
        let Ok(schematic) = cse::Schematic::load(path) else {
            return Self::default();
        };
        let mut placed = Self::of(path, &schematic);
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        placed.files.entry(path).or_default().push(String::new());
        placed
    }

    fn collect(
        &mut self,
        path: &Path,
        schematic: &cse::Schematic,
        chain: &str,
        ancestors: &mut Vec<PathBuf>,
    ) {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if ancestors.contains(&canonical) {
            return;
        }
        if ancestors.len() > MAX_HIERARCHY_DEPTH {
            self.incomplete = true;
            return;
        }
        ancestors.push(canonical);
        for sheet in schematic.sheets.iter() {
            let child = parent_dir(path).join(sheet.file());
            let Ok(loaded) = cse::Schematic::load(&child) else {
                self.incomplete = true;
                continue;
            };
            let child = child.canonicalize().unwrap_or(child);
            let chain = format!("{chain}/{}", sheet.uuid);
            self.collect(&child, &loaded, &chain, ancestors);
            if !ancestors.contains(&child) {
                self.files.entry(child).or_default().push(chain);
            }
        }
        ancestors.pop();
    }
}

/// Re-key every file whose places change when a sheet symbol starts or stops
/// placing a file. `sheet_paths` are the hierarchy paths of that symbol,
/// `gone` the files it placed before and `placed` those it places now. Each
/// file gets the paths the project's other sheets give it and the new ones.
///
/// A file that only loses a place is left out when nothing else places it, the
/// hierarchy cannot be read in full to prove which of its paths are gone, or
/// it cannot be patched: none of these stops the edit, and an unplaced file
/// keeps its paths, so placing it again reconciles them.
fn relink_files(
    located: &SheetParent,
    sheet_paths: &[String],
    gone: &SheetsBelow,
    placed: &SheetsBelow,
    next_page: &mut u32,
    label: &str,
) -> anyhow::Result<Vec<Relink>> {
    let under_sheet = |path: &String| {
        sheet_paths
            .iter()
            .any(|sheet| format!("{path}/").starts_with(&format!("{sheet}/")))
    };
    let files: BTreeSet<&PathBuf> = gone.files.keys().chain(placed.files.keys()).collect();
    let mut relinks = Vec::new();
    for file in files {
        // Only a hierarchy that loops leads back to the parent.
        if super::same_schematic_document(file, &located.path) {
            continue;
        }
        let chains = placed.files.get(file).map_or(&[][..], Vec::as_slice);
        let added: Vec<String> = sheet_paths
            .iter()
            .flat_map(|sheet| chains.iter().map(move |chain| format!("{sheet}{chain}")))
            .collect();
        let gains = !added.is_empty();
        // An unreadable sheet below could lead to any file but the placed one.
        let known = !gains || !placed.incomplete || chains == [""];
        let link = match located.live_paths_of(file) {
            Some(mut live) if known => {
                live.retain(|path| !under_sheet(path));
                live.extend(added);
                ChildLink::Exact(live)
            }
            _ => ChildLink::Added(added),
        };
        let (ChildLink::Exact(paths) | ChildLink::Added(paths)) = &link;
        if paths.is_empty() {
            continue;
        }
        let relink = read_consistent(file)
            .map_err(anyhow::Error::from)
            .and_then(|before| {
                Relink::new(file, before, link, &located.project_name, next_page, label)
            });
        match relink {
            Ok(relink) => relinks.extend(relink),
            Err(error) if gains => return Err(error),
            Err(_) => {}
        }
    }
    Ok(relinks)
}

/// The changed symbol count, the transitions and the links to verify.
fn split_relinks(relinks: Vec<Relink>) -> (usize, Vec<FileTransition>, Vec<(PathBuf, ChildLink)>) {
    let changed = relinks.iter().map(|relink| relink.changed).sum();
    let (transitions, links) = relinks
        .into_iter()
        .map(|relink| (relink.transition, (relink.path, relink.link)))
        .unzip();
    (changed, transitions, links)
}

/// Check each committed file against the paths it was given.
fn verify_relinks(
    relinks: &[(PathBuf, ChildLink)],
    project_name: &str,
    operation: &str,
) -> Option<CallToolResult> {
    relinks
        .iter()
        .find_map(|(path, link)| link.verify(path, project_name, operation))
}

/// The hierarchy paths of one of `located`'s sheet symbols.
fn sheet_symbol_paths(located: &SheetParent, sheet_uuid: &str) -> Vec<String> {
    located
        .instance_paths
        .iter()
        .map(|path| format!("{path}/{sheet_uuid}"))
        .collect()
}

/// The project whose sheet tree holds the file, or the file's own name when
/// none is proven to.
fn owning_project_name(path: &Path) -> String {
    match super::resolve_schematic_ownership(path) {
        Ok(Some(owner)) => project_name_for(&owner.project_file),
        _ => project_name_for(path),
    }
}

/// The deepest folder holding every transition, where one journal can cover
/// them all: `folder` itself unless a nested sheet lies outside it.
fn transaction_folder(folder: &Path, transitions: &[FileTransition]) -> PathBuf {
    let resolve = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut shared = resolve(folder);
    for transition in transitions {
        let target = resolve(&parent_dir(transition.path()));
        while !target.starts_with(&shared) && shared.pop() {}
    }
    shared
}

// ─── Handlers ───────────────────────────────────────────────────────────────

async fn handle_add_hierarchical_sheet(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let parent_path = get_path(args, "schematic")?;
    let sheet_file = match require_str(args, "sheet_file") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let sheet_name = opt_str(args, "sheet_name").unwrap_or("Sheet").to_string();
    let x = opt_f64(args, "x").unwrap_or(50.0);
    let y = opt_f64(args, "y").unwrap_or(50.0);
    let width = match opt_positive_f64(args, "width") {
        Ok(width) => width.unwrap_or(80.0),
        Err(error) => return Ok(error),
    };
    let height = match opt_positive_f64(args, "height") {
        Ok(height) => height.unwrap_or(50.0),
        Err(error) => return Ok(error),
    };
    let dir = parent_dir(&parent_path);
    let child_path = dir.join(&sheet_file);

    let relative = Path::new(&sheet_file);
    let valid_relative = !relative.is_absolute()
        && relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
        && relative
            .extension()
            .is_some_and(|extension| extension == "kicad_sch");
    if !valid_relative {
        return Ok(CallToolResult::error(
            "sheet_file must be a relative .kicad_sch path without parent traversal",
        ));
    }
    if !child_path.parent().is_some_and(Path::is_dir) {
        return Ok(CallToolResult::error(
            "The child sheet directory does not exist",
        ));
    }
    if child_path == parent_path {
        return Ok(CallToolResult::error(
            "A hierarchical sheet cannot reference its parent file",
        ));
    }

    let parent_before = read_consistent(&parent_path)?;
    let parent = cse::Schematic::load(&parent_path)?;

    if parent.sheets.by_name(&sheet_name).is_some() {
        return Ok(CallToolResult::error(format!(
            "Sheet named '{}' already exists in this schematic — use edit_sheet to modify it \
             or pick a different name",
            sheet_name
        )));
    }

    let child_existed = child_path.is_file();
    if child_path.exists() && !child_existed {
        return Ok(CallToolResult::error(
            "The child schematic path exists but is not a regular file",
        ));
    }
    let (parent_base, parent_uuid) = ensure_source_root_uuid(&parent_before)?;
    let located =
        match locate_sheet_parent(&parent_path, &parent_uuid, opt_str(args, "project_name")) {
            Ok(located) => located,
            Err(error) => return Ok(error),
        };
    let parent_instance_path = match located.single_instance_path(&parent_path) {
        Ok(path) => path,
        Err(error) => return Ok(error),
    };
    let project_name = located.project_name.clone();
    let page_number = next_free_page(&parent, &project_name);
    let page = page_number.to_string();
    let parent_base = if located.is_root {
        ensure_hierarchy_root_footer(&parent_base)?
    } else {
        parent_base
    };
    let block = format_hierarchical_sheet(HierarchicalSheetSpec {
        name: &sheet_name,
        file: &sheet_file,
        x,
        y,
        width,
        height,
        project_name: &project_name,
        parent_instance_path: &parent_instance_path,
        page: &page,
    });
    let parent_command = SchematicCommand::insert_item(
        &parent_base,
        block,
        ItemAnchor::BeforeFooter,
        "Add hierarchical sheet",
    )?
    .requiring_unchanged_document();
    let sheet_uuid = parent_command
        .changes
        .first()
        .map(|change| change.id.to_string())
        .ok_or_else(|| anyhow::anyhow!("sheet insertion produced no item change"))?;
    let (parent_after, _) = prepare_command(&parent_path, &parent_base, &parent_command)?;

    let mut transitions = vec![FileTransition::replace(
        &parent_path,
        parent_before,
        parent_after,
    )];
    let mut patched = 0usize;
    let mut links = Vec::new();
    if child_existed {
        cse::Schematic::load(&child_path)?;
        // The child keeps the paths its other sheets still give it and gains
        // the new one. Paths naming a deleted sheet are dropped, but only when
        // the whole hierarchy could be read to prove they are gone.
        let relinks = relink_files(
            &located,
            &[format!("{parent_instance_path}/{sheet_uuid}")],
            &SheetsBelow::default(),
            &SheetsBelow::placing(&child_path),
            &mut (located.next_page().max(page_number + 1)),
            "Link hierarchical child symbols",
        )?;
        let (changed, children, linked) = split_relinks(relinks);
        patched = changed;
        transitions.extend(children);
        links = linked;
    } else {
        transitions.push(FileTransition::create(
            &child_path,
            konnect_sexp::schematic::format_blank_schematic(),
        ));
    }
    commit_file_transaction(transaction_folder(&dir, &transitions), transitions)?;

    if let Some(error) = verify_relinks(&links, &project_name, "add_hierarchical_sheet") {
        return Ok(error);
    }
    let committed = cse::Schematic::load(&parent_path)?;
    let sheet_ref = committed
        .sheets
        .by_name(&sheet_name)
        .ok_or_else(|| anyhow::anyhow!("committed sheet was not readable"))?;
    Ok(CallToolResult::json(&json!({
        "added": sheet_name,
        "sheet": sheet_json(sheet_ref, &project_name),
        "child_file": child_path.display().to_string(),
        "reused_existing_file": child_existed,
        "patched_symbol_instances": patched
    })))
}

async fn handle_edit_sheet(args: &Value, _ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let sheet_name = match require_str(args, "sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let project_name = opt_str(args, "project_name")
        .map(str::to_string)
        .unwrap_or_else(|| owning_project_name(&sch_path));
    let requested_width = match opt_positive_f64(args, "width") {
        Ok(width) => width,
        Err(error) => return Ok(error),
    };
    let requested_height = match opt_positive_f64(args, "height") {
        Ok(height) => height,
        Err(error) => return Ok(error),
    };

    if let Some(new_file) = opt_str(args, "new_file") {
        // KiCad reads the path from the parent sheet's folder, and opens an
        // empty sheet when nothing is there.
        let child_path = parent_dir(&sch_path).join(new_file);
        if !child_path.is_file() {
            return Ok(CallToolResult::error_kind(
                ToolErrorKind::FileNotFound {
                    path: child_path.display().to_string(),
                },
                format!(
                    "new_file '{new_file}' does not name an existing file: {} was not found. \
                     The path is relative to the folder of the schematic holding the sheet. \
                     Nothing was changed.",
                    child_path.display()
                ),
            ));
        }
    }

    let before = read_consistent(&sch_path)?;
    let mut sch = cse::Schematic::load(&sch_path)?;
    let sheet = match sch.sheets.by_name_mut(&sheet_name) {
        Some(s) => s,
        None => {
            return Ok(CallToolResult::error(format!(
                "Sheet '{}' not found",
                sheet_name
            )))
        }
    };
    let sheet_uuid = sheet.uuid.clone();
    let old_file = sheet.file().to_owned();

    // `requested` is what the caller asked to set, `changed` is what actually
    // differs. They diverge when a caller re-asserts the state that is already
    // there, which is a request the sheet can honor.
    let mut requested = Vec::new();
    let mut changed = Vec::new();
    if let Some(new_name) = opt_str(args, "new_name") {
        requested.push("name");
        if sheet.name() != new_name {
            sheet.set_name(new_name);
            changed.push("name");
        }
    }
    if let Some(new_file) = opt_str(args, "new_file") {
        requested.push("file");
        if sheet.file() != new_file {
            sheet.set_file(new_file);
            changed.push("file");
        }
    }
    if let (Some(x), Some(y)) = (opt_f64(args, "x"), opt_f64(args, "y")) {
        requested.push("position");
        if sheet.at.x != x || sheet.at.y != y {
            sheet.move_to(x, y);
            changed.push("position");
        }
    }
    if let (Some(w), Some(h)) = (requested_width, requested_height) {
        requested.push("size");
        if sheet.width != w || sheet.height != h {
            sheet.set_size(w, h);
            changed.push("size");
        }
    }

    if requested.is_empty() {
        return Ok(CallToolResult::error(
            "No fields to change — provide at least one of: new_name, new_file, x+y, width+height",
        ));
    }

    let summary = sheet_json(sheet, &project_name);
    let new_file = sheet.file().to_owned();
    let mut relinks = Vec::new();
    let mut links_project = String::new();
    let mut not_updated = None;
    if changed.contains(&"file") {
        // Repointing may be what repairs the project, so a place that cannot
        // be proven is reported rather than refused.
        let located = match sch.uuid.as_deref() {
            Some(uuid) => locate_sheet_parent(&sch_path, uuid, None)
                .map_err(|_| "its place in the project's sheet tree could not be proven"),
            None => Err("the schematic has no UUID"),
        };
        match located {
            Ok(located) => {
                let dir = parent_dir(&sch_path);
                let placed = SheetsBelow::placing(&dir.join(&new_file));
                if placed.files.is_empty() {
                    not_updated = Some(format!("'{new_file}' could not be read."));
                }
                relinks = relink_files(
                    &located,
                    &sheet_symbol_paths(&located, &sheet_uuid),
                    &SheetsBelow::placing(&dir.join(&old_file)),
                    &placed,
                    &mut located.next_page(),
                    "Link repointed sheet symbols",
                )?;
                links_project = located.project_name;
            }
            Err(reason) => {
                not_updated = Some(format!(
                    "The symbols in '{new_file}' were not keyed to this sheet: {reason}."
                ));
            }
        }
    }
    let (patched, transitions, links) = split_relinks(relinks);
    // Skip the commit outright when nothing differs. Writing would reserialise
    // the whole sheet (#210) and produce a diff for a request that asked for
    // the state already on disk.
    if !changed.is_empty() {
        if let Some(error) = commit_edited_sheet_item(
            &sch_path,
            &before,
            &sch,
            &sheet_uuid,
            "edit_sheet",
            transitions,
        )? {
            return Ok(error);
        }
    }
    if let Some(error) = verify_relinks(&links, &links_project, "edit_sheet") {
        return Ok(error);
    }
    let mut body = json!({
        "edited": sheet_name,
        "changed": !changed.is_empty(),
        "changed_fields": changed,
        "requested_fields": requested,
        "sheet": summary
    });
    if changed.contains(&"file") {
        body["patched_symbol_instances"] = json!(patched);
    }
    if let Some(reason) = not_updated {
        body["instances_not_updated"] = json!(reason);
    }
    Ok(CallToolResult::json(&body))
}

async fn handle_move_sheet(args: &Value, _ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let sheet_name = match require_str(args, "sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let x = match require_f64(args, "x") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y = match require_f64(args, "y") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };

    let before = read_consistent(&sch_path)?;
    let mut sch = cse::Schematic::load(&sch_path)?;
    match sch.sheets.by_name_mut(&sheet_name) {
        Some(sheet) => {
            let sheet_uuid = sheet.uuid.clone();
            let changed = sheet.at.x != x || sheet.at.y != y;
            if changed {
                sheet.move_to(x, y);
                if let Some(error) = commit_edited_sheet_item(
                    &sch_path,
                    &before,
                    &sch,
                    &sheet_uuid,
                    "move_sheet",
                    Vec::new(),
                )? {
                    return Ok(error);
                }
            }
            Ok(CallToolResult::json(
                &json!({ "moved": sheet_name, "x": x, "y": y, "changed": changed }),
            ))
        }
        None => Ok(CallToolResult::error(format!(
            "Sheet '{}' not found",
            sheet_name
        ))),
    }
}

/// Why the project cannot be edited now: KiCad has one of its sheets open, or
/// the board when `board` needs a rewrite.
async fn sheet_move_blocker(
    ctx: &ToolContext,
    sheets: impl Iterator<Item = &PathBuf>,
    board: Option<&Path>,
) -> anyhow::Result<Option<CallToolResult>> {
    // KiCad locks the root it opened, not each child, and its next save would
    // write the old names back, so every sheet of the project is checked.
    for sheet in sheets {
        konnect_sexp::writer::ensure_kicad_design_document_is_closed(sheet)?;
    }
    match board {
        Some(board) => {
            super::pcb_board::refuse_if_board_open_in_kicad(ctx, board, "sheet file rename").await
        }
        None => Ok(None),
    }
}

/// Create `folder` and its missing parents, returning those created, deepest
/// first. Nothing is left behind on failure.
fn create_folders(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let missing: Vec<PathBuf> = folder
        .ancestors()
        .take_while(|ancestor| !ancestor.exists())
        .map(Path::to_path_buf)
        .collect();
    std::fs::create_dir_all(folder).inspect_err(|_| remove_folders(&missing))?;
    Ok(missing)
}

/// Remove folders this call created. One that is not empty was used by
/// someone else meanwhile and stays.
fn remove_folders(created: &[PathBuf]) {
    for folder in created {
        let _ = std::fs::remove_dir(folder);
    }
}

async fn handle_move_sheet_file(args: &Value, ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let requested = get_path(args, "schematic")?;
    let new_file = match require_str(args, "new_file") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if !requested.is_file() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::FileNotFound {
                path: requested.display().to_string(),
            },
            format!("Sheet file not found: {}", requested.display()),
        ));
    }
    if requested.is_symlink() {
        return Ok(invalid_arg(
            "schematic",
            "is a symbolic link; name the file it points to",
        ));
    }
    let owner = match super::resolve_schematic_ownership(&requested) {
        Ok(Some(owner)) => owner,
        Ok(None) => {
            return Ok(invalid_arg(
                "schematic",
                "belongs to no KiCad project, so the sheets that place it are unknown",
            ))
        }
        Err(error) => return Ok(error.into_tool_result()),
    };
    let project_dir = resolve(&parent_dir(&owner.project_file));
    if !dry_run {
        konnect_sexp::recover_file_transactions(&project_dir)?;
    }
    let hierarchy = SheetHierarchy::read(&owner.project_file)?;

    let source = resolve(&requested);
    if hierarchy.roots.contains(&source) {
        return Ok(invalid_arg(
            "schematic",
            "is a root sheet of its project, not a sheet another one places; rename_project \
             renames the root together with the project",
        ));
    }
    let target = resolve(&project_dir.join(new_file));
    if target.extension().and_then(|e| e.to_str()) != Some("kicad_sch") {
        return Ok(invalid_arg(
            "new_file",
            "must name a .kicad_sch file, folder and filename both",
        ));
    }
    if !target.starts_with(&project_dir) {
        return Ok(invalid_arg(
            "new_file",
            "must stay inside the project folder",
        ));
    }
    // The current path is accepted: it moves nothing, and brings board entries
    // left behind by an earlier manual move up to date.
    let moves = target != source;
    if moves && target.symlink_metadata().is_ok() {
        return Ok(CallToolResult::error_kind(
            ToolErrorKind::Conflict {
                paths: vec![target.display().to_string()],
            },
            format!(
                "Refusing to move the sheet: {} already exists. Nothing was changed.",
                target.display()
            ),
        ));
    }

    // Each sheet symbol names its file relative to the sheet that holds it, so
    // two sets change: the symbols that place the moved file, and the symbols
    // inside it, whose own folder moves.
    let mut renamed: BTreeMap<usize, String> = BTreeMap::new();
    let mut affected = HashSet::new();
    for (index, sheet) in hierarchy.uses.iter().enumerate() {
        let (folder, child) = if sheet.child == source {
            (parent_dir(&sheet.parent), &target)
        } else if sheet.parent == source {
            (parent_dir(&target), &sheet.child)
        } else {
            continue;
        };
        affected.insert(index);
        if !moves || (sheet.parent == source && parent_dir(&source) == folder) {
            continue; // Keep the saved spelling of a path that still holds.
        }
        let file = if Path::new(&sheet.file).is_absolute() {
            child.to_string_lossy().into_owned()
        } else {
            relative_sheetfile(&folder, child)
        };
        if file != sheet.file {
            renamed.insert(index, file);
        }
    }

    let relative = |path: &Path| relative_sheetfile(&project_dir, path);
    let after_move = |path: &Path| {
        if path == source {
            target.clone()
        } else {
            path.to_path_buf()
        }
    };
    let mut transitions = Vec::new();
    let mut sheets_updated = Vec::new();
    let parents: BTreeSet<&PathBuf> = renamed
        .keys()
        .map(|index| &hierarchy.uses[*index].parent)
        .collect();
    for parent in parents {
        let changes: Vec<Value> = renamed
            .iter()
            .filter(|(index, _)| hierarchy.uses[**index].parent == *parent)
            .map(|(index, to)| json!({ "from": hierarchy.uses[*index].file, "to": to }))
            .collect();
        sheets_updated.push(json!({
            "file": relative(&after_move(parent)),
            "sheetfiles": changes,
        }));
        transitions.push(FileTransition::replace(
            after_move(parent),
            hierarchy.files[parent].clone(),
            hierarchy.with_sheetfiles(parent, &renamed),
        ));
    }

    // A footprint repeats the text of the sheet symbol its path leads to. Its
    // own text may be older than that symbol's, so the path decides.
    let board = resolve(&owner.project_file.with_extension("kicad_pcb"));
    let mut board_report = Value::Null;
    let mut board_changes = false;
    if board.exists() {
        let before = read_consistent(&board)?;
        let stale: HashSet<&str> = renamed
            .keys()
            .map(|index| hierarchy.uses[*index].file.as_str())
            .collect();
        let mut unmatched = 0usize;
        let (after, hits) = rewrite_board_sheetfiles(&before, |chain, file| {
            match chain.and_then(|chain| hierarchy.placements.get(chain)) {
                Some(index) if affected.contains(index) => Some(
                    renamed
                        .get(index)
                        .unwrap_or(&hierarchy.uses[*index].file)
                        .clone(),
                ),
                Some(_) => None,
                None => {
                    unmatched += usize::from(chain != Some("") && stale.contains(file));
                    None
                }
            }
        });
        board_changes = hits > 0;
        board_report = json!({
            "file": relative(&board),
            "footprints_updated": hits,
            "footprints_unmatched": unmatched,
        });
        if board_changes {
            transitions.push(FileTransition::replace(&board, before, after));
        }
    }

    let nothing_to_do = !moves && transitions.is_empty();
    let blocker = if nothing_to_do {
        Ok(None)
    } else {
        sheet_move_blocker(
            ctx,
            hierarchy.files.keys(),
            board_changes.then_some(board.as_path()),
        )
        .await
    };
    let blocked_by = match blocker {
        Ok(None) => Value::Null,
        blocked if !dry_run => {
            return blocked.map(|refusal| refusal.expect("a missing blocker is handled above"))
        }
        Ok(Some(refusal)) => json!(refusal_message(&refusal)),
        Err(error) => json!(error.to_string()),
    };

    if !dry_run && !nothing_to_do {
        let renames: Vec<(PathBuf, PathBuf)> = moves
            .then(|| (source.clone(), target.clone()))
            .into_iter()
            .collect();
        let journal_dir = journal_folder(
            &project_dir,
            transitions.iter().map(|transition| transition.path()),
        );
        let created = create_folders(&parent_dir(&target)).map_err(|error| {
            anyhow::anyhow!(
                "Cannot create folder {}: {error}. Nothing was changed.",
                parent_dir(&target).display()
            )
        })?;
        let outcome = RenameSet {
            operation: "move_sheet_file",
            folder: &journal_dir,
            renames: &renames,
            transitions,
            targets: &renames,
        }
        .commit();
        if !matches!(outcome, Ok(None)) {
            remove_folders(&created);
        }
        if let Some(failed) = outcome? {
            return Ok(failed);
        }
        if let Some(reason) = sheet_move_unproven(&owner.project_file, &hierarchy, &source, &target)
        {
            return Ok(super::mutation_outcome_uncertain(
                &target,
                "move_sheet_file",
                reason,
            ));
        }
    }

    Ok(CallToolResult::json(&json!({
        "dry_run": dry_run,
        "moved": moves && !dry_run,
        "from": relative(&source),
        "to": relative(&target),
        "sheets_updated": sheets_updated,
        "board": board_report,
        "missing_sheets": hierarchy.missing.iter()
            .map(|path| relative(path))
            .collect::<Vec<_>>(),
        "blocked_by": blocked_by,
    })))
}

fn refusal_message(refusal: &CallToolResult) -> String {
    let crate::mcp::protocol::ToolContent::Text { text } = &refusal.content[0] else {
        return "the board cannot be edited now".to_owned();
    };
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|body| body["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| text.clone())
}

/// Read the hierarchy back: every sheet symbol must lead to the file it did
/// before, the moved one under its new name. `None` when that holds.
fn sheet_move_unproven(
    project_file: &Path,
    before: &SheetHierarchy,
    source: &Path,
    target: &Path,
) -> Option<String> {
    let after = match SheetHierarchy::read(project_file) {
        Ok(after) => after,
        Err(error) => return Some(error.to_string()),
    };
    let leads_to = |hierarchy: &SheetHierarchy| -> BTreeMap<String, PathBuf> {
        hierarchy
            .placements
            .iter()
            .map(|(chain, index)| (chain.clone(), hierarchy.uses[*index].child.clone()))
            .collect()
    };
    let mut expected = leads_to(before);
    for child in expected.values_mut().filter(|child| *child == source) {
        *child = target.to_path_buf();
    }
    (leads_to(&after) != expected)
        .then(|| "The saved sheets no longer lead to the same files.".to_owned())
}

async fn handle_delete_sheet(args: &Value, _ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let sheet_name = match require_str(args, "sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };

    let before = read_consistent(&sch_path)?;
    let sch = cse::Schematic::load(&sch_path)?;
    match sch.sheets.by_name(&sheet_name) {
        Some(removed) => {
            let child_file = removed.file().to_owned();
            let uuid = removed.uuid.clone();
            let command =
                SchematicCommand::delete_item(&before, ItemId::new(uuid.clone())?, "Delete sheet")?;
            let intent = SheetMutationIntent::Absent { uuid: uuid.clone() };
            let child_path = parent_dir(&sch_path).join(&child_file);
            let located = sch
                .uuid
                .as_deref()
                .and_then(|uuid| locate_sheet_parent(&sch_path, uuid, None).ok());
            let relinks = match &located {
                Some(located) => relink_files(
                    located,
                    &sheet_symbol_paths(located, &uuid),
                    &SheetsBelow::placing(&child_path),
                    &SheetsBelow::default(),
                    &mut located.next_page(),
                    "Unlink deleted sheet's symbols",
                )?,
                None => Vec::new(),
            };
            let project_name = located
                .map(|located| located.project_name)
                .unwrap_or_default();
            let (unlinked, transitions, links) = split_relinks(relinks);
            if let Some(error) = commit_verified_sheet_mutation(
                &sch_path,
                &before,
                &command,
                &intent,
                "delete_sheet",
                transitions,
            )? {
                return Ok(error);
            }
            if let Some(error) = verify_relinks(&links, &project_name, "delete_sheet") {
                return Ok(error);
            }
            Ok(CallToolResult::json(&json!({
                "deleted": sheet_name,
                "child_file_preserved": child_file,
                "unlinked_symbol_instances": unlinked,
                "note": "The child schematic file was not deleted. Remaining sheets' page \
                         numbers may now have a gap — call renumber_sheet_pages if needed."
            })))
        }
        None => Ok(CallToolResult::error(format!(
            "Sheet '{}' not found",
            sheet_name
        ))),
    }
}

async fn handle_duplicate_sheet(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let source_name = match require_str(args, "source_sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let new_name = match require_str(args, "new_sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let new_file = match require_str(args, "new_file") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let parent_before = read_consistent(&sch_path)?;
    let parent = cse::Schematic::load(&sch_path)?;

    if parent.sheets.by_name(&new_name).is_some() {
        return Ok(CallToolResult::error(format!(
            "Sheet named '{}' already exists",
            new_name
        )));
    }

    let (src_x, src_y, src_w, src_h, src_file) = match parent.sheets.by_name(&source_name) {
        Some(s) => {
            let (x, y) = s.position();
            (x, y, s.width, s.height, s.file().to_string())
        }
        None => {
            return Ok(CallToolResult::error(format!(
                "Sheet '{}' not found",
                source_name
            )))
        }
    };

    let dir = parent_dir(&sch_path);
    let source_child = dir.join(&src_file);
    let new_child = dir.join(&new_file);

    let relative = Path::new(&new_file);
    let valid_relative = !relative.is_absolute()
        && relative
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_)))
        && relative
            .extension()
            .is_some_and(|extension| extension == "kicad_sch");
    if !valid_relative || !new_child.parent().is_some_and(Path::is_dir) {
        return Ok(CallToolResult::error(
            "new_file must be a relative .kicad_sch path in an existing project directory",
        ));
    }

    if new_child.exists() {
        return Ok(CallToolResult::error(format!(
            "'{}' already exists — pick a different file name, or use add_hierarchical_sheet \
             to link the existing file instead of duplicating",
            new_file
        )));
    }
    if !source_child.exists() {
        return Ok(CallToolResult::error(format!(
            "Source sheet's file '{}' was not found on disk — cannot duplicate",
            src_file
        )));
    }

    const DUPLICATE_OFFSET_MM: f64 = 20.0;
    let (parent_base, parent_uuid) = ensure_source_root_uuid(&parent_before)?;
    let located = match locate_sheet_parent(&sch_path, &parent_uuid, opt_str(args, "project_name"))
    {
        Ok(located) => located,
        Err(error) => return Ok(error),
    };
    let parent_instance_path = match located.single_instance_path(&sch_path) {
        Ok(path) => path,
        Err(error) => return Ok(error),
    };
    let project_name = located.project_name.clone();
    let page_number = next_free_page(&parent, &project_name);
    let page = page_number.to_string();
    let parent_base = if located.is_root {
        ensure_hierarchy_root_footer(&parent_base)?
    } else {
        parent_base
    };
    let block = format_hierarchical_sheet(HierarchicalSheetSpec {
        name: &new_name,
        file: &new_file,
        x: src_x + DUPLICATE_OFFSET_MM,
        y: src_y + DUPLICATE_OFFSET_MM,
        width: src_w,
        height: src_h,
        project_name: &project_name,
        parent_instance_path: &parent_instance_path,
        page: &page,
    });
    let parent_command = SchematicCommand::insert_item(
        &parent_base,
        block,
        ItemAnchor::BeforeFooter,
        "Duplicate hierarchical sheet",
    )?
    .requiring_unchanged_document();
    let sheet_uuid = parent_command
        .changes
        .first()
        .map(|change| change.id.to_string())
        .ok_or_else(|| anyhow::anyhow!("sheet duplication produced no item change"))?;
    let (parent_after, _) = prepare_command(&sch_path, &parent_base, &parent_command)?;

    let source_child_content = read_consistent(&source_child)?;
    // Fresh identities for the copy's own items before the root is renamed;
    // otherwise the duplicate shares every nested UUID with its source.
    let refreshed_child = regenerate_item_uuids(&source_child_content);
    let duplicated_uuid = uuid::Uuid::new_v4().to_string();
    let duplicated_base = replace_source_root_uuid(&refreshed_child, &duplicated_uuid)?;
    // The copy is placed once, so it drops the source's paths in this project.
    let copied_at = format!("{parent_instance_path}/{sheet_uuid}");
    let below = SheetsBelow::of(
        &new_child,
        &cse::Schematic::from_source(&new_child, duplicated_base.clone())?,
    );
    let mut next_page = located.next_page().max(page_number + 1);
    let relinks = relink_files(
        &located,
        std::slice::from_ref(&copied_at),
        &SheetsBelow::default(),
        &below,
        &mut next_page,
        "Link nested sheet symbols",
    )?;
    let link = ChildLink::Exact(vec![copied_at]);
    let (duplicated_after, mut patched) = match link.prepare(
        &new_child,
        &duplicated_base,
        &project_name,
        &mut next_page,
        "Link duplicated child symbols",
    )? {
        Some(prepared) => prepared,
        None => (duplicated_base, 0),
    };
    let mut transitions = vec![
        FileTransition::replace(&sch_path, parent_before, parent_after),
        FileTransition::create(&new_child, duplicated_after),
    ];
    let mut links = vec![(new_child.clone(), link)];
    let (changed, children, linked) = split_relinks(relinks);
    patched += changed;
    transitions.extend(children);
    links.extend(linked);
    commit_file_transaction(transaction_folder(&dir, &transitions), transitions)?;
    if let Some(error) = verify_relinks(&links, &project_name, "duplicate_sheet") {
        return Ok(error);
    }

    let committed = cse::Schematic::load(&sch_path)?;
    let sheet_ref = committed
        .sheets
        .by_name(&new_name)
        .ok_or_else(|| anyhow::anyhow!("duplicated sheet was not readable"))?;
    Ok(CallToolResult::json(&json!({
        "duplicated_from": source_name,
        "sheet": sheet_json(sheet_ref, &project_name),
        "child_file": new_child.display().to_string(),
        "patched_symbol_instances": patched
    })))
}

async fn handle_get_sheet_hierarchy(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let root_path = get_path(args, "schematic")?;
    let project_name = opt_str(args, "project_name")
        .map(str::to_string)
        .unwrap_or_else(|| owning_project_name(&root_path));

    if !root_path.exists() {
        return Ok(CallToolResult::error(format!(
            "Schematic '{}' not found",
            root_path.display()
        )));
    }

    let mut visited = HashSet::new();
    let tree = build_hierarchy_node(&root_path, &project_name, 0, &mut visited)?;
    Ok(CallToolResult::json(&tree))
}

pub(crate) fn build_hierarchy_node(
    path: &Path,
    project_name: &str,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> anyhow::Result<Value> {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());

    if depth > MAX_HIERARCHY_DEPTH {
        return Ok(json!({
            "file": path.display().to_string(),
            "error": "max hierarchy depth exceeded — possible reference cycle",
            "children": []
        }));
    }
    if !visited.insert(canon.clone()) {
        return Ok(json!({
            "file": path.display().to_string(),
            "error": "cycle detected — this file is already an ancestor in this tree",
            "children": []
        }));
    }

    let sch = match cse::Schematic::load(path) {
        Ok(s) => s,
        Err(e) => {
            visited.remove(&canon);
            return Ok(json!({
                "file": path.display().to_string(),
                "error": format!("failed to load: {}", e),
                "children": []
            }));
        }
    };

    let dir = parent_dir(path);
    let mut children = Vec::new();
    for sheet in sch.sheets.iter() {
        let child_path = dir.join(sheet.file());
        let mut node = sheet_json(sheet, project_name);
        if child_path.exists() {
            let sub = build_hierarchy_node(&child_path, project_name, depth + 1, visited)?;
            node["children"] = sub["children"].clone();
            if let Some(err) = sub.get("error") {
                node["error"] = err.clone();
            }
        } else {
            node["children"] = json!([]);
            node["error"] = json!("child file not found on disk");
        }
        children.push(node);
    }
    visited.remove(&canon);

    Ok(json!({
        "file": path.display().to_string(),
        "children": children
    }))
}

async fn handle_renumber_sheet_pages(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let root_path = get_path(args, "schematic")?;
    let project_name = opt_str(args, "project_name")
        .map(str::to_string)
        .unwrap_or_else(|| owning_project_name(&root_path));

    if !root_path.exists() {
        return Ok(CallToolResult::error(format!(
            "Schematic '{}' not found",
            root_path.display()
        )));
    }

    if let Ok(Some(owner)) = super::resolve_schematic_ownership(&root_path) {
        let is_root = |root: &PathBuf| super::same_schematic_document(root, &root_path);
        if !owner.roots.iter().any(is_root) {
            return Ok(invalid_arg(
                "schematic",
                &format!(
                    "is a sheet inside the project rooted at {}; pages are numbered from a root \
                     sheet, so pass that one",
                    owner.root_schematic.display()
                ),
            ));
        }
    }

    // Page paths are hierarchical instance paths rooted at the root sheet's
    // UUID ("/<root-uuid>", then "/<root-uuid>/<sheet-uuid>" one level down),
    // matching what eeschema writes.
    let root_before = read_consistent(&root_path)?;
    let (root_base, root_uuid) = ensure_source_root_uuid(&root_before)?;
    let root_prefix = format!("/{root_uuid}");

    let mut next_page = 2u32; // page 1 is always the root, left untouched
    let mut renumbered = Vec::new();
    let mut visited = HashSet::new();
    let mut transitions = Vec::new();
    collect_renumber_transitions(
        &root_path,
        &root_prefix,
        &project_name,
        &mut next_page,
        &mut renumbered,
        &mut visited,
        Some((&root_before, &root_base, &root_uuid)),
        &mut transitions,
    )?;
    if !transitions.is_empty() {
        commit_file_transaction(parent_dir(&root_path), transitions)?;
    }

    Ok(CallToolResult::json(&json!({
        "renumbered_count": renumbered.len(),
        "pages": renumbered
    })))
}

#[allow(clippy::too_many_arguments)]
fn collect_renumber_transitions(
    path: &Path,
    hier_prefix: &str,
    project_name: &str,
    next_page: &mut u32,
    renumbered: &mut Vec<Value>,
    visited: &mut HashSet<PathBuf>,
    source_override: Option<(&str, &str, &str)>,
    transitions: &mut Vec<FileTransition>,
) -> anyhow::Result<()> {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canon.clone()) {
        return Ok(()); // cycle guard — already on this DFS path, skip
    }

    let loaded_before = source_override
        .map(|(before, _, _)| before.to_owned())
        .unwrap_or(read_consistent(path)?);
    let command_source = source_override
        .map(|(_, base, _)| base)
        .unwrap_or(loaded_before.as_str());
    let mut sch = cse::Schematic::load(path)?;
    if let Some((_, _, root_uuid)) = source_override {
        sch.uuid = Some(root_uuid.to_owned());
    }
    let dir = parent_dir(path);
    let mut changed_ids = Vec::new();

    // Snapshot the sheet order first: recursing below needs `sch` unborrowed.
    let sheet_order: Vec<(String, String, String)> = sch
        .sheets
        .iter()
        .map(|s| (s.name().to_string(), s.file().to_string(), s.uuid.clone()))
        .collect();

    for (name, file, sheet_uuid) in &sheet_order {
        let page = next_page.to_string();
        *next_page += 1;
        if let Some(sheet) = sch.sheets.by_name_mut(name) {
            if sheet.page(project_name) != Some(page.as_str()) {
                sheet.set_page(project_name, hier_prefix, &page);
                changed_ids.push(ItemId::new(sheet.uuid.clone())?);
            }
        }
        renumbered.push(json!({ "sheet_name": name, "file": file, "page": page }));

        let child_path = dir.join(file);
        if child_path.exists() {
            let child_prefix = format!("{}/{}", hier_prefix, sheet_uuid);
            collect_renumber_transitions(
                &child_path,
                &child_prefix,
                project_name,
                next_page,
                renumbered,
                visited,
                None,
                transitions,
            )?;
        }
    }

    let replacement = if changed_ids.is_empty() {
        command_source.to_owned()
    } else {
        let command = SchematicCommand::replace_items_from_document(
            command_source,
            &sch.to_source(),
            changed_ids,
            "Renumber hierarchical sheets",
        )?;
        prepare_command(path, command_source, &command)?.0
    };
    if replacement != loaded_before {
        transitions.push(FileTransition::replace(path, loaded_before, replacement));
    }
    visited.remove(&canon);
    Ok(())
}

async fn handle_import_sheet_pins(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let sheet_name = match require_str(args, "sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let side = opt_str(args, "side").unwrap_or("right").to_string();
    let rotation = match sheet_pin_rotation_for(&side) {
        Ok(r) => r,
        Err(e) => return Ok(e),
    };

    let before = read_consistent(&sch_path)?;
    let mut parent = cse::Schematic::load(&sch_path)?;
    let dir = parent_dir(&sch_path);

    let (child_path, sheet_x, sheet_y, sheet_w, sheet_h) = match parent.sheets.by_name(&sheet_name)
    {
        Some(s) => {
            let (x, y) = s.position();
            (dir.join(s.file()), x, y, s.width, s.height)
        }
        None => {
            return Ok(CallToolResult::error(format!(
                "Sheet '{}' not found",
                sheet_name
            )))
        }
    };

    if !child_path.exists() {
        return Ok(CallToolResult::error(format!(
            "Child file '{}' not found on disk — cannot read its hierarchical labels",
            child_path.display()
        )));
    }
    let child = cse::Schematic::load(&child_path)?;
    let label_names: Vec<(String, String)> = child
        .hierarchical_labels
        .iter()
        .map(|l| {
            (
                l.text.clone(),
                l.shape.clone().unwrap_or_else(|| "passive".to_string()),
            )
        })
        .collect();

    let sheet = parent
        .sheets
        .by_name_mut(&sheet_name)
        .expect("looked up above");
    let sheet_uuid = sheet.uuid.clone();
    let sheet_box = SheetBox::of(sheet);

    // A left/right edge runs down the box, so pins stack in y along it; a
    // top/bottom edge runs across, so they stack in x. Either way the pinned
    // coordinate is the edge's own, and the rotation says which edge that is.
    let stacks_in_y = side == "right" || side == "left";
    let edge_x = if side == "right" {
        sheet_x + sheet_w
    } else {
        sheet_x
    };
    let edge_y = if side == "bottom" {
        sheet_y + sheet_h
    } else {
        sheet_y
    };

    // The stack continues after the pin that reaches furthest down *this* edge.
    // How many pins are on the edge does not say where they are: an edge holding
    // pins in slots 1 and 3 holds two, and starting at slot 3 puts the import on
    // top of the second one. Only the coordinate can answer where the stack ends,
    // so the slot each pin occupies is derived from it and the largest is taken.
    // The rotation is what says which edge a pin is on, so it is what selects
    // the pins to measure.
    //
    // A coordinate that is not on a slot rounds outward, so the next slot clears
    // it, and one before the edge's origin cannot drag the stack backwards. The
    // tolerance absorbs the division's own error — 7.62 / 2.54 is 3.0000000000000004
    // and must be slot 3, not 4 — while staying a thousand times finer than the
    // nanometre KiCad stores a coordinate in.
    let slot_origin = if stacks_in_y { sheet_y } else { sheet_x };
    let slot_of = |coord: f64| -> usize {
        (((coord - slot_origin) / SHEET_PIN_SPACING_MM) - SLOT_EPSILON)
            .ceil()
            .max(0.0) as usize
    };
    //
    // Two kinds of pin cannot say where the stack ends, and neither may be
    // measured. A pin whose rotation names no edge — absent, or an angle KiCad
    // does not map — belongs to no edge, and one sitting on the opposite edge
    // would measure as this edge's far corner. A pin that names this edge but
    // lies past the end of it is the same problem from the other direction:
    // `edit_sheet` resizes a sheet without moving its pins, so shrinking one
    // strands them beyond the new corner, and measuring such a pin refuses
    // every later import onto an edge that holds no valid pin at all — a call
    // that used to work, turned into an error by the precision.
    //
    // Both reserve a slot instead. That pushes the stack outward, which is
    // always safe, without ever inventing an overflow. A well-formed file has
    // neither kind, so this changes nothing for one.
    let capacity = sheet_pin_edge_capacity(sheet_box, &side);
    let (span_start, span_end) = sheet_box
        .edge(&side)
        .map(|e| (e.span_start, e.span_end))
        .unwrap_or((slot_origin, slot_origin));

    // Two questions, and they are not the same one. *Where does the stack end?*
    // is answered only by the pins that are genuinely on this edge. *Which slots
    // must an imported pin avoid?* is answered by every pin that could occupy
    // one — and a bare count cannot answer it, because a count says how many
    // pins to step over, not which coordinates they are sitting on. An import of
    // several labels steps past the count and then writes straight onto the pin.
    // That was this tool's original defect and it survived one round of fixing it
    // for the pins that could be measured.
    //
    // A pin that cannot be attributed to this edge still contributes its
    // coordinate, and so does the point KiCad would clamp it to: a pin past the
    // end of the edge does not stay there, it is pulled back to the corner, and
    // on an edge whose length is an exact number of slots that corner *is* a
    // slot an import would otherwise use.
    let mut furthest = 0usize;
    let mut taken: BTreeSet<usize> = BTreeSet::new();
    // `f64::clamp` asserts `min <= max` and panics otherwise, and the span is
    // built as `origin` and `origin + size` — so a sheet with a negative size
    // inverts it. `edit_sheet` writes any size it is given, so that box is
    // reachable through this crate's own API, and a panic there takes the server
    // down instead of returning an error. Order the bounds and use min/max.
    let (span_lo, span_hi) = if span_start <= span_end {
        (span_start, span_end)
    } else {
        (span_end, span_start)
    };
    let block = |coord: f64, taken: &mut BTreeSet<usize>| {
        taken.insert(slot_of(coord));
        taken.insert(slot_of(coord.max(span_lo).min(span_hi)));
    };
    for pin in &sheet.pins {
        let coord = if stacks_in_y { pin.at.y } else { pin.at.x };
        match sheet_pin_side_for_rotation(pin.at.rotation) {
            Some(pin_side) if pin_side == side.as_str() => {
                let slot = slot_of(coord);
                if slot <= capacity {
                    furthest = furthest.max(slot);
                }
                block(coord, &mut taken);
            }
            // A pin the rotation puts on another edge shares no coordinate with
            // this one, so projecting it here would block a slot for nothing.
            Some(_) => {}
            None => block(coord, &mut taken),
        }
    }
    let filled_through = taken
        .iter()
        .copied()
        .filter(|s| *s <= capacity)
        .max()
        .unwrap_or(0)
        .max(furthest);
    let free_below = filled_through.saturating_sub(
        taken
            .iter()
            .filter(|s| **s >= 1 && **s <= filled_through)
            .count(),
    );

    // Plan the whole import before any of it is written. These positions are
    // generated here rather than supplied, so an overflow is not something the
    // caller can see coming — and a loop that wrote as it went would already
    // have committed the pins before the one that did not fit. Every generated
    // point goes through the same edge guard `add_sheet_pin` uses.
    let mut planned: Vec<(String, String, f64, f64)> = Vec::new();
    let mut planned_names: HashSet<String> = HashSet::new();
    let mut skipped_existing = Vec::new();
    let mut slot = furthest;
    for (name, shape) in label_names {
        if sheet.pin_by_name(&name).is_some() || planned_names.contains(&name) {
            skipped_existing.push(name);
            continue;
        }
        let pin_type = if ALLOWED_PIN_TYPES.contains(&shape.as_str()) {
            shape
        } else {
            "passive".to_string()
        };
        // Step over any slot something already stands on. The stack still
        // continues after the furthest pin on the edge rather than filling gaps
        // below it; this only refuses to write on top of what is there.
        slot += 1;
        while taken.contains(&slot) {
            slot += 1;
        }
        let offset = SHEET_PIN_SPACING_MM * slot as f64;
        let (pin_x, pin_y) = if stacks_in_y {
            (edge_x, sheet_y + offset)
        } else {
            (sheet_x + offset, edge_y)
        };
        if ensure_pin_is_on_sheet_edge(sheet_box, &sheet_name, &side, pin_x, pin_y).is_err() {
            return Ok(sheet_pin_edge_is_full(
                sheet_box,
                &sheet_name,
                &side,
                filled_through,
                free_below,
                &name,
            ));
        }
        planned_names.insert(name.clone());
        planned.push((name, pin_type, pin_x, pin_y));
    }

    let mut imported = Vec::new();
    for (name, pin_type, pin_x, pin_y) in planned {
        let mut pin = cse::SheetPin::new(name.as_str(), pin_type.as_str(), pin_x, pin_y);
        pin.at.rotation = Some(rotation);
        imported.push(pin.name.clone());
        sheet.add_pin(pin);
    }

    if !imported.is_empty() {
        if let Some(error) = commit_edited_sheet_item(
            &sch_path,
            &before,
            &parent,
            &sheet_uuid,
            "import_sheet_pins",
            Vec::new(),
        )? {
            return Ok(error);
        }
    }

    // Read the side back off a pin that was actually saved, rather than echoing
    // the argument. An import that wrote nothing has no pin to read and reports
    // no side rather than asserting one.
    let written_side = match imported.first() {
        Some(name) => {
            let saved = read_back_sheet_pin(&sch_path, &sheet_name, name)?;
            sheet_pin_side_for_rotation(saved.at.rotation)
        }
        None => None,
    };

    Ok(CallToolResult::json(&json!({
        "sheet": sheet_name,
        "side": written_side,
        "imported_pins": imported,
        "skipped_existing": skipped_existing
    })))
}

async fn handle_add_sheet_pin(args: &Value, _ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let sheet_name = match require_str(args, "sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let pin_name = match require_str(args, "pin_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let pin_type = match require_str(args, "pin_type") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    if let Err(e) = validate_pin_type(&pin_type) {
        return Ok(e);
    }
    let x = match require_f64(args, "x") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    let y = match require_f64(args, "y") {
        Ok(v) => v,
        Err(e) => return Ok(e),
    };
    // Absent `side` keeps the behaviour every existing caller has: rotation 0,
    // and no opinion about where the position sits. The edge check below rides
    // on the argument, so nothing that used to be accepted starts being refused.
    let requested_side = opt_str(args, "side");
    let side = requested_side.unwrap_or("right").to_string();
    let rotation = match sheet_pin_rotation_for(&side) {
        Ok(r) => r,
        Err(e) => return Ok(e),
    };

    let before = read_consistent(&sch_path)?;
    let mut sch = cse::Schematic::load(&sch_path)?;
    let sheet = match sch.sheets.by_name_mut(&sheet_name) {
        Some(s) => s,
        None => {
            return Ok(CallToolResult::error(format!(
                "Sheet '{}' not found",
                sheet_name
            )))
        }
    };
    let sheet_uuid = sheet.uuid.clone();
    let sheet_box = SheetBox::of(sheet);

    if sheet.pin_by_name(&pin_name).is_some() {
        return Ok(CallToolResult::error(format!(
            "Sheet '{}' already has a pin named '{}'",
            sheet_name, pin_name
        )));
    }

    if requested_side.is_some() {
        if let Err(e) = ensure_pin_is_on_sheet_edge(sheet_box, &sheet_name, &side, x, y) {
            return Ok(e);
        }
    }

    let mut pin = cse::SheetPin::new(pin_name.as_str(), pin_type.as_str(), x, y);
    pin.at.rotation = Some(rotation);
    sheet.add_pin(pin);
    if let Some(error) = commit_edited_sheet_item(
        &sch_path,
        &before,
        &sch,
        &sheet_uuid,
        "add_sheet_pin",
        Vec::new(),
    )? {
        return Ok(error);
    }

    // Position and side come off the saved pin, not out of the arguments.
    let saved = read_back_sheet_pin(&sch_path, &sheet_name, &pin_name)?;
    Ok(CallToolResult::json(&json!({
        "added_pin": pin_name,
        "sheet": sheet_name,
        "pin_type": pin_type,
        "x": saved.at.x,
        "y": saved.at.y,
        "side": sheet_pin_side_for_rotation(saved.at.rotation)
    })))
}

async fn handle_edit_sheet_pin(args: &Value, _ctx: &ToolContext) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let sheet_name = match require_str(args, "sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let pin_name = match require_str(args, "pin_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    if let Some(pt) = opt_str(args, "pin_type") {
        if let Err(e) = validate_pin_type(pt) {
            return Ok(e);
        }
    }
    let requested_side = opt_str(args, "side").map(str::to_string);
    let requested_rotation = match requested_side.as_deref().map(sheet_pin_rotation_for) {
        Some(Ok(r)) => Some(r),
        Some(Err(e)) => return Ok(e),
        None => None,
    };

    let before = read_consistent(&sch_path)?;
    let mut sch = cse::Schematic::load(&sch_path)?;
    let sheet = match sch.sheets.by_name_mut(&sheet_name) {
        Some(s) => s,
        None => {
            return Ok(CallToolResult::error(format!(
                "Sheet '{}' not found",
                sheet_name
            )))
        }
    };
    let sheet_uuid = sheet.uuid.clone();
    let sheet_box = SheetBox::of(sheet);
    let pin = match sheet.pin_by_name_mut(&pin_name) {
        Some(p) => p,
        None => {
            return Ok(CallToolResult::error(format!(
                "Pin '{}' not found on sheet '{}'",
                pin_name, sheet_name
            )))
        }
    };

    // `requested` is what the caller asked to set, `changed` what actually
    // differs — the same split `edit_sheet` makes, and for the same reason: a
    // caller that re-asserts the state already there has made a legal request
    // that changed nothing, and the response has to be able to say so.
    let mut requested = Vec::new();
    let mut changed = Vec::new();
    if let Some(new_name) = opt_str(args, "new_name") {
        requested.push("name");
        pin.name = new_name.to_string();
        changed.push("name");
    }
    if let Some(pt) = opt_str(args, "pin_type") {
        requested.push("pin_type");
        pin.pin_type = pt.to_string();
        changed.push("pin_type");
    }
    if let (Some(x), Some(y)) = (opt_f64(args, "x"), opt_f64(args, "y")) {
        requested.push("position");
        pin.at.x = x;
        pin.at.y = y;
        changed.push("position");
    }
    // Checked against where the pin ends up, so `side` and `x`+`y` in one call
    // are judged together rather than against the position being replaced. The
    // edge still has to be a legal one for the pin's position even when the pin
    // is already on it, so the guard runs before the delta is taken.
    if let (Some(side), Some(rotation)) = (requested_side.as_deref(), requested_rotation) {
        requested.push("side");
        if let Err(e) =
            ensure_pin_is_on_sheet_edge(sheet_box, &sheet_name, side, pin.at.x, pin.at.y)
        {
            return Ok(e);
        }
        if pin.at.rotation != Some(rotation) {
            pin.at.rotation = Some(rotation);
            changed.push("side");
        }
    }

    // `new_name` may have just renamed it, so the read-back below has to look
    // for the name the pin carries now.
    let saved_name = pin.name.clone();

    if requested.is_empty() {
        return Ok(CallToolResult::error(
            "No fields to change — provide at least one of: new_name, pin_type, side, x+y",
        ));
    }

    // Nothing differs, so nothing is written: a commit here would reserialise
    // the sheet (#210) for a request that asked for the state already on disk.
    if !changed.is_empty() {
        if let Some(error) = commit_edited_sheet_item(
            &sch_path,
            &before,
            &sch,
            &sheet_uuid,
            "edit_sheet_pin",
            Vec::new(),
        )? {
            return Ok(error);
        }
    }

    // Reported off the saved pin rather than the in-memory one, for the same
    // reason as `add_sheet_pin`: the response has to describe the file.
    let saved = read_back_sheet_pin(&sch_path, &sheet_name, &saved_name)?;
    let summary = json!({
        "name": saved.name,
        "pin_type": saved.pin_type,
        "x": saved.at.x,
        "y": saved.at.y,
        "side": sheet_pin_side_for_rotation(saved.at.rotation)
    });

    Ok(CallToolResult::json(&json!({
        "edited_pin": pin_name,
        "sheet": sheet_name,
        "changed": !changed.is_empty(),
        "changed_fields": changed,
        "requested_fields": requested,
        "pin": summary
    })))
}

async fn handle_delete_sheet_pin(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let sch_path = get_path(args, "schematic")?;
    let sheet_name = match require_str(args, "sheet_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };
    let pin_name = match require_str(args, "pin_name") {
        Ok(v) => v.to_string(),
        Err(e) => return Ok(e),
    };

    let before = read_consistent(&sch_path)?;
    let mut sch = cse::Schematic::load(&sch_path)?;
    let sheet = match sch.sheets.by_name_mut(&sheet_name) {
        Some(s) => s,
        None => {
            return Ok(CallToolResult::error(format!(
                "Sheet '{}' not found",
                sheet_name
            )))
        }
    };
    let sheet_uuid = sheet.uuid.clone();
    let sheet_file = sheet.file().to_owned();
    let vacated: Vec<(f64, f64)> = sheet
        .pins
        .iter()
        .filter(|pin| pin.name == pin_name)
        .map(cse::SheetPin::position)
        .collect();

    if !sheet.remove_pin(&pin_name) {
        return Ok(CallToolResult::error(format!(
            "Pin '{}' not found on sheet '{}'",
            pin_name, sheet_name
        )));
    }
    // Read from the edited model before committing it, so a sheet this cannot
    // follow is refused while nothing has been written.
    let (dangling_wires, unconnected_labels) =
        unconnected_at(&parse_sexp(&sch.to_source())?, &vacated);
    if let Some(error) = commit_edited_sheet_item(
        &sch_path,
        &before,
        &sch,
        &sheet_uuid,
        "delete_sheet_pin",
        Vec::new(),
    )? {
        return Ok(error);
    }

    Ok(CallToolResult::json(&json!({
        "deleted_pin": pin_name,
        "sheet": sheet_name,
        "dangling_wires": dangling_wires,
        "unconnected_labels": unconnected_labels,
        "child_sheet": matching_child_labels(&parent_dir(&sch_path), &sheet_file, &pin_name)
    })))
}

/// The wires and buses in `tree` with an end at one of `points` that nothing
/// holds there, and the labels at those points that attach to nothing.
fn unconnected_at(
    tree: &konnect_sexp::SexpNode,
    points: &[(f64, f64)],
) -> (Vec<Value>, Vec<Value>) {
    let wires = extract_wires(tree);
    let buses = extract_buses(tree);
    let labels = extract_all_net_labels(tree);
    let index = ConnectivityIndex::build(tree, &wires, &buses, &labels, COINCIDENT_TOLERANCE);
    let meets = |x: f64, y: f64, (px, py): (f64, f64)| {
        points_coincident(x, y, px, py, COINCIDENT_TOLERANCE)
    };
    let vacated = |x: f64, y: f64| points.iter().any(|&point| meets(x, y, point));
    let ends = |line: &Wire| [(line.x1, line.y1), (line.x2, line.y2)];

    // The index judges wire ends for every tool. It has no such rule for
    // buses, which only a label, a sheet pin or another bus can hold here.
    let bus_end_held = |bus: &Wire, x: f64, y: f64| {
        index.has_label(x, y)
            || index.has_sheet_pin(x, y)
            || buses.iter().any(|other| {
                !std::ptr::eq(other, bus) && ends(other).iter().any(|&end| meets(x, y, end))
            })
    };
    let report = |kind: &str, line: &Wire, (x, y): (f64, f64)| {
        json!({
            "uuid": line.uuid,
            "kind": kind,
            "x1": line.x1, "y1": line.y1, "x2": line.x2, "y2": line.y2,
            "dangling_at": { "x": x, "y": y }
        })
    };
    let mut dangling = Vec::new();
    for wire in &wires {
        for (x, y) in ends(wire) {
            if vacated(x, y) && !index.terminates_wire_end(x, y) {
                dangling.push(report("wire", wire, (x, y)));
            }
        }
    }
    for bus in &buses {
        for (x, y) in ends(bus) {
            if vacated(x, y) && !bus_end_held(bus, x, y) {
                dangling.push(report("bus", bus, (x, y)));
            }
        }
    }

    let unconnected_labels = labels
        .iter()
        .filter(|label| label.kind != LabelKind::PowerSymbol)
        .filter(|label| vacated(label.x, label.y))
        .filter(|label| {
            let (x, y) = (label.x, label.y);
            !index.on_wire(x, y)
                && !index.on_bus(x, y)
                && !index.has_pin(x, y)
                && !index.has_sheet_pin(x, y)
        })
        .map(|label| json!({ "uuid": label.uuid, "net": label.net, "x": label.x, "y": label.y }))
        .collect();
    (dangling, unconnected_labels)
}

/// Whether the child sheet still has a hierarchical label named `pin_name`.
/// `has_matching_label` is null, with an `error`, when the child cannot be read.
fn matching_child_labels(dir: &Path, sheet_file: &str, pin_name: &str) -> Value {
    match cse::Schematic::load(dir.join(sheet_file)) {
        Ok(child) => {
            let matching: Vec<Value> = child
                .hierarchical_labels
                .iter()
                .filter(|label| label.text == pin_name)
                .map(|label| json!({ "uuid": label.uuid, "x": label.at.x, "y": label.at.y }))
                .collect();
            json!({
                "file": sheet_file,
                "has_matching_label": !matching.is_empty(),
                "matching_labels": matching
            })
        }
        Err(error) => json!({
            "file": sheet_file,
            "has_matching_label": null,
            "error": format!("The child sheet could not be read: {error}")
        }),
    }
}

async fn handle_validate_sheet_pins(
    args: &Value,
    _ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let root_path = get_path(args, "schematic")?;

    if !root_path.exists() {
        return Ok(CallToolResult::error(format!(
            "Schematic '{}' not found",
            root_path.display()
        )));
    }

    let mut issues = Vec::new();
    let mut visited = HashSet::new();
    collect_pin_mismatches(&root_path, 0, &mut visited, &mut issues)?;

    Ok(CallToolResult::json(&json!({
        "issue_count": issues.len(),
        "issues": issues
    })))
}

fn collect_pin_mismatches(
    path: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    issues: &mut Vec<Value>,
) -> anyhow::Result<()> {
    let canon = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if depth > MAX_HIERARCHY_DEPTH || !visited.insert(canon.clone()) {
        return Ok(());
    }

    let sch = match cse::Schematic::load(path) {
        Ok(s) => s,
        Err(_) => {
            visited.remove(&canon);
            return Ok(());
        }
    };
    let dir = parent_dir(path);

    for sheet in sch.sheets.iter() {
        let child_path = dir.join(sheet.file());
        // Check the parent geometry even if its child is unavailable. KiCad
        // relocates inconsistent pins on load and can silently join their nets.
        for pin in &sheet.pins {
            let (x, y) = pin.position();
            let side = sheet_pin_side_for_rotation(pin.at.rotation);
            let invalid = match side {
                Some(side) => {
                    ensure_pin_is_on_sheet_edge(SheetBox::of(sheet), sheet.name(), side, x, y)
                        .is_err()
                }
                None => true,
            };
            if invalid {
                let expected_edge = side.and_then(|side| SheetBox::of(sheet).edge(side));
                issues.push(json!({
                    "schematic": path.display().to_string(),
                    "sheet": sheet.name(),
                    "file": sheet.file(),
                    "pin": pin.name,
                    "kind": if side.is_some() { "pin_position_mismatch" } else { "invalid_pin_rotation" },
                    "stored_position": { "x": x, "y": y, "rotation": pin.at.rotation },
                    "expected_edge": expected_edge.map(|edge| json!({
                        "side": side,
                        "axis": edge.axis,
                        "coordinate": edge.coordinate,
                        "span_axis": edge.span_axis,
                        "span_start": edge.span_start,
                        "span_end": edge.span_end
                    })),
                    "error": "Stored sheet-pin position/rotation does not identify a valid point on its sheet edge; KiCad may relocate the pin and merge nets",
                    "recovery": "Choose the intended side and an on-edge position with edit_sheet_pin, then inspect the KiCad netlist before continuing; this validator does not repair pins"
                }));
            }
        }
        if !child_path.exists() {
            issues.push(json!({
                "sheet": sheet.name(),
                "file": sheet.file(),
                "error": "child file not found on disk"
            }));
            continue;
        }
        let child = cse::Schematic::load(&child_path)?;
        let label_names: HashSet<String> = child
            .hierarchical_labels
            .iter()
            .map(|l| l.text.clone())
            .collect();
        let pin_names: HashSet<String> = sheet.pins.iter().map(|p| p.name.clone()).collect();

        let labels_without_pins: Vec<&String> = label_names.difference(&pin_names).collect();
        let pins_without_labels: Vec<&String> = pin_names.difference(&label_names).collect();

        if !labels_without_pins.is_empty() || !pins_without_labels.is_empty() {
            issues.push(json!({
                "sheet": sheet.name(),
                "file": sheet.file(),
                "labels_without_pins": labels_without_pins,
                "pins_without_labels": pins_without_labels
            }));
        }

        collect_pin_mismatches(&child_path, depth + 1, visited, issues)?;
    }
    visited.remove(&canon);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::error::extract_error_kind;
    use crate::tools::{ServerConfig, ToolContext};
    use std::sync::Arc;
    use tempfile::TempDir;

    fn test_ctx() -> ToolContext {
        let config = ServerConfig {
            kicad_cli: "kicad-cli".into(),
            kicad_binary: "kicad".into(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: false,
        };
        ToolContext::new(config, Arc::new(crate::router::ToolRouter::new()))
    }

    fn blank_schematic(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        create_blank_schematic(&path).unwrap();
        path
    }

    #[tokio::test]
    async fn create_schematic_writes_root_uuid() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.kicad_sch");
        let ctx = test_ctx();

        let result = handle_create_schematic(&json!({ "path": path.display().to_string() }), &ctx)
            .await
            .unwrap();
        assert!(!result.is_error);

        let sch = cse::Schematic::load(&path).unwrap();
        assert!(
            sch.uuid.is_some(),
            "root (uuid ...) is required for KiCAD's netlister to resolve instance paths"
        );
    }

    #[tokio::test]
    async fn create_schematic_defaults_to_a4() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh.kicad_sch");
        handle_create_schematic(&json!({ "path": path.display().to_string() }), &test_ctx())
            .await
            .unwrap();
        let out = std::fs::read_to_string(&path).unwrap();
        assert!(out.contains("(paper \"A4\")"), "got {out}");
    }

    #[tokio::test]
    async fn create_schematic_honours_size_and_orientation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.kicad_sch");
        let result = handle_create_schematic(
            &json!({ "path": path.display().to_string(), "size": "A3", "portrait": true }),
            &test_ctx(),
        )
        .await
        .unwrap();
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("expected text")
        };
        // The dimensions are reported swapped for portrait, matching
        // set_schematic_page.
        assert!(text.contains("\"width_mm\":297"), "got {text}");
        assert!(text.contains("\"height_mm\":420"), "got {text}");

        let out = std::fs::read_to_string(&path).unwrap();
        assert!(out.contains("(paper \"A3\" portrait)"), "got {out}");
        // The orientation token has to survive cse's normalising rewrite:
        // KiCad rejects a `(paper …)` it cannot parse.
        assert_eq!(
            cse::Schematic::load(&path).unwrap().paper.as_deref(),
            Some("A3")
        );
    }

    #[tokio::test]
    async fn create_schematic_refuses_an_unknown_size_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope.kicad_sch");
        let result = handle_create_schematic(
            &json!({ "path": path.display().to_string(), "size": "A9" }),
            &test_ctx(),
        )
        .await
        .unwrap();
        assert!(result.is_error);
        assert!(!path.exists(), "a rejected size must leave no file behind");
    }

    #[tokio::test]
    async fn add_hierarchical_sheet_creates_child_file_and_links_it() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();

        let args = json!({
            "schematic": root.display().to_string(),
            "sheet_file": "power.kicad_sch",
            "sheet_name": "Power Supply",
            "x": 20.0, "y": 20.0
        });
        let result = handle_add_hierarchical_sheet(&args, &ctx).await.unwrap();
        assert!(!result.is_error);

        assert!(tmp.path().join("power.kicad_sch").exists());
        let parent = cse::Schematic::load(&root).unwrap();
        assert_eq!(parent.sheets.len(), 1);
        assert_eq!(
            parent.sheets.by_name("Power Supply").unwrap().file(),
            "power.kicad_sch"
        );
        // Pages are stored under the default project name (the file stem) at
        // the parent's "/<root-uuid>" instance path.
        assert_eq!(
            parent.sheets.by_name("Power Supply").unwrap().page("root"),
            Some("2")
        );
        let source = std::fs::read_to_string(&root).unwrap();
        let tree = parse_sexp(&source).unwrap();
        let root_instance = tree
            .find("sheet_instances")
            .and_then(|instances| instances.find("path"))
            .expect("a hierarchical root needs its canonical page-1 instance");
        assert_eq!(
            root_instance.get(1).and_then(|value| value.as_str()),
            Some("/")
        );
        assert_eq!(
            root_instance
                .find("page")
                .and_then(|page| page.get(1))
                .and_then(|value| value.as_str()),
            Some("1")
        );
        assert_eq!(tree.find_str("embedded_fonts"), Some("no"));
    }

    #[test]
    fn hierarchy_root_footer_is_idempotent() {
        let source = crate::tools::blank_schematic_template();
        let once = ensure_hierarchy_root_footer(&source).unwrap();
        let twice = ensure_hierarchy_root_footer(&once).unwrap();

        assert_eq!(twice, once, "existing footer records must be preserved");
        assert_eq!(once.matches("(sheet_instances").count(), 1);
        assert_eq!(once.matches("(embedded_fonts no)").count(), 1);
    }

    fn result_json(result: &CallToolResult) -> Value {
        let text = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        serde_json::from_str(&text).unwrap()
    }

    async fn sheet_at(tmp: &TempDir, ctx: &ToolContext, x: f64, y: f64) -> PathBuf {
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let args = json!({
            "schematic": root.display().to_string(),
            "sheet_file": "power.kicad_sch",
            "sheet_name": "Power",
            "x": x, "y": y
        });
        handle_add_hierarchical_sheet(&args, ctx).await.unwrap();
        root
    }

    #[tokio::test]
    async fn edit_sheet_accepts_the_position_the_sheet_already_has() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_at(&tmp, &ctx, 20.0, 20.0).await;
        let before = std::fs::read_to_string(&root).unwrap();

        let args = json!({
            "schematic": root.display().to_string(),
            "sheet_name": "Power",
            "x": 20.0, "y": 20.0
        });
        let result = handle_edit_sheet(&args, &ctx).await.unwrap();

        assert!(!result.is_error, "an idempotent edit is not an error");
        let body = result_json(&result);
        assert_eq!(body["changed"], json!(false));
        assert_eq!(body["changed_fields"], json!([]));
        assert_eq!(body["requested_fields"], json!(["position"]));
        assert_eq!(
            std::fs::read_to_string(&root).unwrap(),
            before,
            "a no-op edit leaves the file alone"
        );
    }

    #[tokio::test]
    async fn direct_sheet_handlers_refuse_non_positive_sizes_without_writing() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_at(&tmp, &ctx, 20.0, 20.0).await;
        let before = std::fs::read_to_string(&root).unwrap();

        let edited = handle_edit_sheet(
            &json!({
                "schematic": root.display().to_string(),
                "sheet_name": "Power",
                "width": 80.0,
                "height": -20.0
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(edited.is_error);
        let body = result_json(&edited);
        assert_eq!(body["error"]["kind"], "invalid_argument");
        assert_eq!(body["error"]["field"], "height");
        assert_eq!(std::fs::read_to_string(&root).unwrap(), before);

        let child = tmp.path().join("invalid-size.kicad_sch");
        let added = handle_add_hierarchical_sheet(
            &json!({
                "schematic": root.display().to_string(),
                "sheet_file": "invalid-size.kicad_sch",
                "width": 0.0,
                "height": 50.0
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(added.is_error);
        let body = result_json(&added);
        assert_eq!(body["error"]["kind"], "invalid_argument");
        assert_eq!(body["error"]["field"], "width");
        assert_eq!(std::fs::read_to_string(&root).unwrap(), before);
        assert!(!child.exists());
    }

    #[tokio::test]
    async fn edit_sheet_reports_only_the_fields_that_differ() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_at(&tmp, &ctx, 20.0, 20.0).await;

        // Position is restated, the name is genuinely new.
        let args = json!({
            "schematic": root.display().to_string(),
            "sheet_name": "Power",
            "new_name": "Power Supply",
            "x": 20.0, "y": 20.0
        });
        let result = handle_edit_sheet(&args, &ctx).await.unwrap();

        assert!(!result.is_error);
        let body = result_json(&result);
        assert_eq!(body["changed"], json!(true));
        assert_eq!(body["changed_fields"], json!(["name"]));
        assert_eq!(body["requested_fields"], json!(["name", "position"]));
    }

    #[tokio::test]
    async fn move_sheet_accepts_the_position_the_sheet_already_has() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_at(&tmp, &ctx, 20.0, 20.0).await;

        let args = json!({
            "schematic": root.display().to_string(),
            "sheet_name": "Power",
            "x": 20.0, "y": 20.0
        });
        let result = handle_move_sheet(&args, &ctx).await.unwrap();

        assert!(!result.is_error, "an idempotent move is not an error");
        assert_eq!(result_json(&result)["changed"], json!(false));
    }

    #[tokio::test]
    async fn edit_sheet_is_idempotent_on_a_sheet_konnect_already_wrote() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_at(&tmp, &ctx, 20.0, 20.0).await;
        let move_it = json!({
            "schematic": root.display().to_string(),
            "sheet_name": "Power",
            "x": 30.0, "y": 30.0
        });

        // The first edit rewrites the sheet in Konnect's own serialisation, so
        // the block round-trips byte-for-byte from here on. That is the state
        // in which the reported error appeared.
        let first = handle_edit_sheet(&move_it, &ctx).await.unwrap();
        assert!(!first.is_error);
        assert_eq!(result_json(&first)["changed"], json!(true));
        let settled = std::fs::read_to_string(&root).unwrap();

        let second = handle_edit_sheet(&move_it, &ctx).await.unwrap();

        assert!(
            !second.is_error,
            "re-asserting the current position must not error"
        );
        assert_eq!(result_json(&second)["changed"], json!(false));
        assert_eq!(std::fs::read_to_string(&root).unwrap(), settled);
    }

    #[tokio::test]
    async fn edit_sheet_pin_accepts_the_position_the_pin_already_has() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_at(&tmp, &ctx, 20.0, 20.0).await;
        let add = json!({
            "schematic": root.display().to_string(),
            "sheet_name": "Power",
            "pin_name": "VCC",
            "pin_type": "input",
            "x": 20.0, "y": 25.0
        });
        handle_add_sheet_pin(&add, &ctx).await.unwrap();

        let restate = json!({
            "schematic": root.display().to_string(),
            "sheet_name": "Power",
            "pin_name": "VCC",
            "x": 20.0, "y": 25.0
        });
        handle_edit_sheet_pin(&restate, &ctx).await.unwrap();
        let result = handle_edit_sheet_pin(&restate, &ctx).await.unwrap();

        // This handler does no field pre-comparison; it reaches the command
        // layer with an identical block and relies on the no-op being legal.
        assert!(
            !result.is_error,
            "the relaxed command layer covers callers that do not pre-compare"
        );
    }

    #[tokio::test]
    async fn edit_sheet_still_rejects_a_call_with_no_fields() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_at(&tmp, &ctx, 20.0, 20.0).await;

        let args = json!({
            "schematic": root.display().to_string(),
            "sheet_name": "Power"
        });
        let result = handle_edit_sheet(&args, &ctx).await.unwrap();

        assert!(result.is_error, "asking for nothing is still an error");
    }

    #[tokio::test]
    async fn add_hierarchical_sheet_rejects_duplicate_name() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();

        let args = json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" });
        handle_add_hierarchical_sheet(&args, &ctx).await.unwrap();

        let args2 = json!({ "schematic": root.display().to_string(), "sheet_file": "b.kicad_sch", "sheet_name": "A" });
        let result = handle_add_hierarchical_sheet(&args2, &ctx).await.unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn second_sheet_gets_next_free_page() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();

        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "b.kicad_sch", "sheet_name": "B" }),
            &ctx,
        )
        .await
        .unwrap();

        let parent = cse::Schematic::load(&root).unwrap();
        assert_eq!(parent.sheets.by_name("A").unwrap().page("root"), Some("2"));
        assert_eq!(parent.sheets.by_name("B").unwrap().page("root"), Some("3"));
    }

    #[tokio::test]
    async fn edit_sheet_renames_and_resizes() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_edit_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "new_name": "Renamed", "width": 100.0, "height": 60.0 }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);

        let parent = cse::Schematic::load(&root).unwrap();
        assert!(parent.sheets.by_name("A").is_none());
        let renamed = parent.sheets.by_name("Renamed").unwrap();
        assert_eq!(renamed.width, 100.0);
        assert_eq!(renamed.height, 60.0);
    }

    /// KiCad reads a sheet's file relative to the folder of the sheet that
    /// places it, so a file found only from the project folder is missing.
    #[tokio::test]
    async fn edit_sheet_refuses_a_new_file_missing_from_the_parents_folder() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let folder = tmp.path().join("sheets");
        std::fs::create_dir(&folder).unwrap();
        let parent = blank_schematic(&folder, "parent.kicad_sch");
        blank_schematic(&folder, "beside.kicad_sch");
        blank_schematic(tmp.path(), "above.kicad_sch");
        handle_add_hierarchical_sheet(
            &json!({ "schematic": parent, "sheet_file": "amp.kicad_sch", "sheet_name": "Amp" }),
            &ctx,
        )
        .await
        .unwrap();

        let before = std::fs::read_to_string(&parent).unwrap();
        for new_file in ["typo.kicad_sch", "above.kicad_sch", "."] {
            let result = handle_edit_sheet(
                &json!({ "schematic": parent, "sheet_name": "Amp", "new_name": "Renamed",
                         "new_file": new_file }),
                &ctx,
            )
            .await
            .unwrap();
            assert!(result.is_error, "{new_file:?} was accepted");
            assert_eq!(
                result_json(&result)["error"]["kind"],
                json!("file_not_found")
            );
            assert_eq!(
                std::fs::read_to_string(&parent).unwrap(),
                before,
                "{new_file:?}"
            );
        }
        for new_file in ["beside.kicad_sch", "../above.kicad_sch"] {
            let result = handle_edit_sheet(
                &json!({ "schematic": parent, "sheet_name": "Amp", "new_file": new_file }),
                &ctx,
            )
            .await
            .unwrap();
            assert!(!result.is_error, "{new_file}: {result:?}");
            let saved = cse::Schematic::load(&parent).unwrap();
            assert_eq!(saved.sheets.by_name("Amp").unwrap().file(), new_file);
        }
    }

    #[tokio::test]
    async fn edit_sheet_with_no_fields_errors() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_edit_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn move_sheet_updates_position_only() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A", "x": 10.0, "y": 10.0 }),
            &ctx,
        )
        .await
        .unwrap();

        handle_move_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "x": 99.0, "y": 88.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("A").unwrap();
        assert_eq!(sheet.position(), (99.0, 88.0));
    }

    #[tokio::test]
    async fn delete_sheet_removes_reference_but_keeps_child_file() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_delete_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);

        let parent = cse::Schematic::load(&root).unwrap();
        assert!(parent.sheets.is_empty());
        assert!(tmp.path().join("a.kicad_sch").exists());
    }

    #[tokio::test]
    async fn delete_sheet_not_found_errors() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        let result = handle_delete_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "Nope" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn duplicate_sheet_copies_file_independently() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "amp.kicad_sch", "sheet_name": "Amp1", "x": 10.0, "y": 10.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_duplicate_sheet(
            &json!({
                "schematic": root.display().to_string(),
                "source_sheet_name": "Amp1",
                "new_sheet_name": "Amp2",
                "new_file": "amp2.kicad_sch"
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);
        assert!(tmp.path().join("amp2.kicad_sch").exists());

        let parent = cse::Schematic::load(&root).unwrap();
        assert_eq!(parent.sheets.len(), 2);
        let amp2 = parent.sheets.by_name("Amp2").unwrap();
        assert_eq!(amp2.file(), "amp2.kicad_sch");
        assert_eq!(amp2.position(), (30.0, 30.0)); // offset from source (10,10)

        // Independent files: the two schematics have different internal UUIDs.
        let sch1 = cse::Schematic::load(tmp.path().join("amp.kicad_sch")).unwrap();
        let sch2 = cse::Schematic::load(tmp.path().join("amp2.kicad_sch")).unwrap();
        assert_ne!(sch1.uuid, sch2.uuid);
    }

    fn declared_uuids(source: &str) -> HashSet<String> {
        const DECLARATION: &str = "(uuid \"";
        let mut found = HashSet::new();
        let mut rest = source;
        while let Some(at) = rest.find(DECLARATION) {
            let body = &rest[at + DECLARATION.len()..];
            let Some(end) = body.find('"') else { break };
            found.insert(body[..end].to_owned());
            rest = &body[end + 1..];
        }
        found
    }

    #[test]
    fn regenerating_uuids_replaces_declarations_and_the_paths_that_name_them() {
        let source = r#"(kicad_sch
  (symbol (lib_id "Device:R") (uuid "sym-a")
    (instances (project "demo" (path "/root-a/sym-a" (reference "R1"))))
  )
  (text "see sym-a in the notes" (uuid "text-a"))
  (sheet_instances (path "/root-a" (page "2")))
)
"#;

        let out = regenerate_item_uuids(source);

        let before = declared_uuids(source);
        let after = declared_uuids(&out);
        assert_eq!(before.len(), 2, "fixture declares two UUIDs");
        assert_eq!(after.len(), 2, "the copy declares two UUIDs");
        assert!(
            before.is_disjoint(&after),
            "every declaration must change: {before:?} vs {after:?}"
        );

        // The instance path naming the renamed symbol follows it.
        let new_symbol = out
            .split_once("(uuid \"")
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(id, _)| id.to_owned())
            .expect("symbol uuid present");
        assert!(
            out.contains(&format!("(path \"/root-a/{new_symbol}\"")),
            "the path must follow the renamed item:\n{out}"
        );

        // Strings that are not declared UUIDs are left alone — including a
        // sentence that merely contains one, and "root-a", which is a path
        // segment but was never declared here.
        assert!(out.contains("(project \"demo\""), "{out}");
        assert!(out.contains("(reference \"R1\")"), "{out}");
        assert!(out.contains("(lib_id \"Device:R\")"), "{out}");
        assert!(
            out.contains("\"see sym-a in the notes\""),
            "text content must survive verbatim:\n{out}"
        );
        assert!(out.contains("(path \"/root-a\" (page \"2\"))"), "{out}");
    }

    #[test]
    fn regenerating_uuids_leaves_a_document_without_any_alone() {
        let source = "(kicad_sch\n  (lib_symbols)\n)\n";
        assert_eq!(regenerate_item_uuids(source), source);
    }

    /// The scan walks every quoted string in the file, so an escaped quote
    /// inside text content must not shift it out of step — a bug there
    /// corrupts the whole document, not just the annotation.
    #[test]
    fn regenerating_uuids_survives_escaped_quotes_in_text() {
        let source = r#"(kicad_sch
  (text "a \"b\" c" (uuid "text-a"))
  (generator "konnect")
)
"#;

        let out = regenerate_item_uuids(source);

        assert!(
            out.contains("(generator \"konnect\")"),
            "a later string was corrupted by the escape:\n{out}"
        );
        assert!(out.contains(r#""a \"b\" c""#), "{out}");
        assert!(!out.contains("text-a"), "{out}");
    }

    /// The report: `add_schematic_text` then `duplicate_sheet` leaves both
    /// sheets carrying the same text UUID.
    #[tokio::test]
    async fn duplicate_sheet_gives_the_copy_its_own_item_uuids() {
        const SOURCE_TEXT_UUID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({
                "schematic": root.display().to_string(),
                "sheet_file": "amp.kicad_sch",
                "sheet_name": "Amp1",
                "x": 10.0, "y": 10.0
            }),
            &ctx,
        )
        .await
        .unwrap();

        // An annotation in the child, shaped as add_schematic_text writes one.
        let child = tmp.path().join("amp.kicad_sch");
        let content = std::fs::read_to_string(&child).unwrap();
        let cut = content.rfind(')').unwrap();
        let block = format!(
            "\n  (text \"NOTE\"\n    (at 10 10 0)\n    \
             (effects (font (size 1.27 1.27)) (justify left bottom))\n    \
             (uuid \"{SOURCE_TEXT_UUID}\")\n  )\n"
        );
        std::fs::write(
            &child,
            format!("{}{}{}", &content[..cut], block, &content[cut..]),
        )
        .unwrap();

        let result = handle_duplicate_sheet(
            &json!({
                "schematic": root.display().to_string(),
                "source_sheet_name": "Amp1",
                "new_sheet_name": "Amp2",
                "new_file": "amp2.kicad_sch"
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);

        let source_ids = declared_uuids(&std::fs::read_to_string(&child).unwrap());
        let copy_ids =
            declared_uuids(&std::fs::read_to_string(tmp.path().join("amp2.kicad_sch")).unwrap());

        assert!(
            source_ids.contains(SOURCE_TEXT_UUID),
            "the source keeps its own annotation"
        );
        assert!(
            !copy_ids.contains(SOURCE_TEXT_UUID),
            "the copy kept the source's text UUID"
        );
        assert!(
            source_ids.is_disjoint(&copy_ids),
            "no UUID may be shared between a sheet and its copy:\n{source_ids:?}\n{copy_ids:?}"
        );
        assert_eq!(
            source_ids.len(),
            copy_ids.len(),
            "same items, new identities"
        );
    }

    #[tokio::test]
    async fn duplicate_sheet_refuses_to_overwrite_existing_file() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();
        // A second, unrelated sheet already occupies "b.kicad_sch".
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "b.kicad_sch", "sheet_name": "B" }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_duplicate_sheet(
            &json!({
                "schematic": root.display().to_string(),
                "source_sheet_name": "A",
                "new_sheet_name": "A-copy",
                "new_file": "b.kicad_sch"
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn get_sheet_hierarchy_returns_nested_tree() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "mid.kicad_sch", "sheet_name": "Mid" }),
            &ctx,
        )
        .await
        .unwrap();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": tmp.path().join("mid.kicad_sch").display().to_string(), "sheet_file": "leaf.kicad_sch", "sheet_name": "Leaf" }),
            &ctx,
        )
        .await
        .unwrap();

        let result =
            handle_get_sheet_hierarchy(&json!({ "schematic": root.display().to_string() }), &ctx)
                .await
                .unwrap();
        assert!(!result.is_error);

        let text = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        let tree: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(tree["children"][0]["name"], "Mid");
        assert_eq!(tree["children"][0]["children"][0]["name"], "Leaf");
    }

    #[tokio::test]
    async fn get_sheet_hierarchy_reports_missing_child_file() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "gone.kicad_sch", "sheet_name": "Gone" }),
            &ctx,
        )
        .await
        .unwrap();
        std::fs::remove_file(tmp.path().join("gone.kicad_sch")).unwrap();

        let result =
            handle_get_sheet_hierarchy(&json!({ "schematic": root.display().to_string() }), &ctx)
                .await
                .unwrap();
        let text = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        let tree: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(tree["children"][0]["error"], "child file not found on disk");
    }

    #[tokio::test]
    async fn renumber_sheet_pages_closes_gap_after_delete() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        for (file, name) in [
            ("a.kicad_sch", "A"),
            ("b.kicad_sch", "B"),
            ("c.kicad_sch", "C"),
        ] {
            handle_add_hierarchical_sheet(
                &json!({ "schematic": root.display().to_string(), "sheet_file": file, "sheet_name": name }),
                &ctx,
            )
            .await
            .unwrap();
        }
        // A=2, B=3, C=4. Delete B, leaving a gap at page 3.
        handle_delete_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "B" }),
            &ctx,
        )
        .await
        .unwrap();

        let result =
            handle_renumber_sheet_pages(&json!({ "schematic": root.display().to_string() }), &ctx)
                .await
                .unwrap();
        assert!(!result.is_error);

        let parent = cse::Schematic::load(&root).unwrap();
        assert_eq!(parent.sheets.by_name("A").unwrap().page("root"), Some("2"));
        assert_eq!(parent.sheets.by_name("C").unwrap().page("root"), Some("3"));
    }

    #[tokio::test]
    async fn linking_existing_file_with_symbols_patches_instance_paths() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let child_path = tmp.path().join("reused.kicad_sch");
        create_blank_schematic(&child_path).unwrap();

        // Put a symbol in the child file before it's ever linked.
        {
            let mut child = cse::Schematic::load(&child_path).unwrap();
            let mut sym = cse::Symbol::new("Device:R", 10.0, 10.0);
            sym.set_reference("R1");
            child.add_symbol(sym);
            child.overwrite().unwrap();
        }

        let ctx = test_ctx();
        let result = handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "reused.kicad_sch", "sheet_name": "Reused" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);

        let child = cse::Schematic::load(&child_path).unwrap();
        let sym = child.symbols.by_reference("R1").unwrap();
        // eeschema path format: "/<root-uuid>/<sheet-symbol-uuid>", keyed
        // under the default project name (the parent file's stem).
        let parent = cse::Schematic::load(&root).unwrap();
        let hier_path = format!(
            "/{}/{}",
            parent.uuid.as_deref().expect("root uuid must exist"),
            parent.sheets.by_name("Reused").unwrap().uuid
        );
        assert!(sym.has_instance_path("root", &hier_path));
    }

    // ─── PR-B: sheet pin lifecycle ─────────────────────────────────────────

    fn add_label(sch_path: &Path, text: &str, shape: &str, x: f64, y: f64) {
        let mut sch = cse::Schematic::load(sch_path).unwrap();
        sch.add_hierarchical_label(text, shape, x, y);
        sch.overwrite().unwrap();
    }

    #[tokio::test]
    async fn import_sheet_pins_creates_matching_pins_from_labels() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "power.kicad_sch", "sheet_name": "Power" }),
            &ctx,
        )
        .await
        .unwrap();
        let child_path = tmp.path().join("power.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        add_label(&child_path, "GND", "passive", 5.0, 10.0);

        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "Power" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("Power").unwrap();
        assert_eq!(sheet.pins.len(), 2);
        assert_eq!(sheet.pin_by_name("VIN").unwrap().pin_type, "input");
        assert_eq!(sheet.pin_by_name("GND").unwrap().pin_type, "passive");
    }

    #[tokio::test]
    async fn import_sheet_pins_skips_already_imported_names() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "power.kicad_sch", "sheet_name": "Power" }),
            &ctx,
        )
        .await
        .unwrap();
        let child_path = tmp.path().join("power.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);

        handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "Power" }),
            &ctx,
        )
        .await
        .unwrap();
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "Power" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);

        let parent = cse::Schematic::load(&root).unwrap();
        assert_eq!(parent.sheets.by_name("Power").unwrap().pins.len(), 1); // not duplicated
    }

    #[tokio::test]
    async fn add_sheet_pin_writes_a_rotation_kicad_can_load() {
        // Regression for #303: the pin used to be written as `(at x y)` with no
        // rotation, and KiCAD then refused to load the whole schematic.
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "TESTNET", "pin_type": "input", "x": 100.0, "y": 105.0 }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);

        let written = std::fs::read_to_string(&root).unwrap();
        assert!(
            written.contains("(at 100 105 0)"),
            "sheet pin must be written with a rotation, got: {}",
            written
                .lines()
                .skip_while(|l| !l.contains("(pin \"TESTNET\""))
                .take(3)
                .collect::<Vec<_>>()
                .join("\n")
        );

        // And it must survive a reload through the same parser.
        let parent = cse::Schematic::load(&root).unwrap();
        let pin_rotation = parent.sheets.by_name("A").unwrap().pins[0].at.rotation;
        assert_eq!(pin_rotation, Some(0.0));
    }

    #[tokio::test]
    async fn add_sheet_pin_rejects_duplicate_name() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();

        let args = json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "VCC", "pin_type": "input", "x": 90.0, "y": 55.0 });
        let result = handle_add_sheet_pin(&args, &ctx).await.unwrap();
        assert!(!result.is_error);

        let result2 = handle_add_sheet_pin(&args, &ctx).await.unwrap();
        assert!(result2.is_error);
    }

    // ─── sheet pin sides ───────────────────────────────────────────────────
    //
    // The default sheet `handle_add_hierarchical_sheet` writes is 80 × 50 at
    // (50, 50), so its edges are x = 50 (left), x = 130 (right), y = 50 (top)
    // and y = 100 (bottom).

    /// A sheet with the default box, plus the paths to work on it.
    async fn sheet_for_pins(tmp: &TempDir, ctx: &ToolContext) -> PathBuf {
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            ctx,
        )
        .await
        .unwrap();
        root
    }

    fn pin_rotation(root: &Path, pin_name: &str) -> Option<f64> {
        cse::Schematic::load(root)
            .unwrap()
            .sheets
            .by_name("A")
            .unwrap()
            .pin_by_name(pin_name)
            .unwrap()
            .at
            .rotation
    }

    #[tokio::test]
    async fn add_sheet_pin_writes_the_rotation_each_side_selects() {
        // KiCad reads a sheet pin's edge from its rotation, so `side` has to
        // reach the file as an angle. 90 and 270 were unreachable from any tool.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        // name, side, position on that edge, the angle KiCad reads it back as
        let cases = [
            ("R_PIN", "right", 130.0, 55.0, 0.0),
            ("T_PIN", "top", 60.0, 50.0, 90.0),
            ("L_PIN", "left", 50.0, 60.0, 180.0),
            ("B_PIN", "bottom", 70.0, 100.0, 270.0),
        ];
        for (name, side, x, y, expected_rotation) in cases {
            let result = handle_add_sheet_pin(
                &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                         "pin_name": name, "pin_type": "input",
                         "x": x, "y": y, "side": side }),
                &ctx,
            )
            .await
            .unwrap();
            assert!(!result.is_error, "{side} pin refused: {:?}", result.content);
            assert_eq!(
                result_json(&result)["side"],
                json!(side),
                "the reported side must be read back off the written pin"
            );
            assert_eq!(
                pin_rotation(&root, name),
                Some(expected_rotation),
                "'{side}' must reach the file as {expected_rotation}"
            );
        }
    }

    #[tokio::test]
    async fn add_sheet_pin_refuses_a_position_off_the_named_edge() {
        // The whole point of the parameter: KiCad would accept this write and
        // then move the pin to the top edge, so the file would stop describing
        // what the editor shows.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        let result = handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "STRAY", "pin_type": "input",
                     "x": 60.0, "y": 75.0, "side": "top" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error, "a position off the named edge must refuse");
        let message = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        assert!(
            message.contains("'top' edge") && message.contains("y = 50"),
            "the refusal must name the edge and where it is, got: {message}"
        );
        let sheet_pins = cse::Schematic::load(&root)
            .unwrap()
            .sheets
            .by_name("A")
            .unwrap()
            .pins
            .len();
        assert_eq!(sheet_pins, 0, "a refused call must write nothing");
    }

    #[tokio::test]
    async fn add_sheet_pin_without_a_side_still_accepts_any_position() {
        // Scope test, not coverage: it survives neutering every new guard. It
        // is here because the change has to be purely additive — the position
        // check rides on `side`, so a caller that never passed one keeps the
        // behaviour it had, off-edge position and all.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        let result = handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "LEGACY", "pin_type": "input", "x": 100.0, "y": 105.0 }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(!result.is_error, "an old-style call must keep working");
        assert_eq!(pin_rotation(&root, "LEGACY"), Some(0.0));
    }

    #[tokio::test]
    async fn add_sheet_pin_refuses_a_position_past_the_end_of_the_named_edge() {
        // Measured against KiCad 10.0.6: a pin on the right edge's x but below
        // the box was rewritten from `(at 130 140 0)` to `(at 130 100 0)` — the
        // edge constrains the pin along its length as well as across it.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        let result = handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "PAST_END", "pin_type": "input",
                     "x": 130.0, "y": 140.0, "side": "right" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error, "a position past the corner must refuse");
        let message = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        assert!(
            message.contains("past the end of the 'right' edge") && message.contains("to 100"),
            "the refusal must say the edge ran out and where, got: {message}"
        );
    }

    #[tokio::test]
    async fn add_sheet_pin_accepts_a_pin_on_a_corner() {
        // Both corners of an edge are on it: KiCad left `(at 130 50 0)` and
        // `(at 130 100 0)` untouched, so the span check has to be inclusive.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        for (name, y) in [("TOP_CORNER", 50.0), ("BOTTOM_CORNER", 100.0)] {
            let result = handle_add_sheet_pin(
                &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                         "pin_name": name, "pin_type": "input",
                         "x": 130.0, "y": y, "side": "right" }),
                &ctx,
            )
            .await
            .unwrap();
            assert!(!result.is_error, "{name} refused: {:?}", result.content);
        }
    }

    #[tokio::test]
    async fn add_sheet_pin_refuses_a_side_that_is_not_an_edge() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        let result = handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "VCC", "pin_type": "input",
                     "x": 130.0, "y": 55.0, "side": "north" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error, "'north' is not a sheet edge");
    }

    /// The pin the file holds, read back the long way round rather than through
    /// the handler that is under test.
    fn saved_pin(root: &Path, pin_name: &str) -> cse::SheetPin {
        cse::Schematic::load(root)
            .unwrap()
            .sheets
            .by_name("A")
            .unwrap()
            .pin_by_name(pin_name)
            .unwrap()
            .clone()
    }

    #[tokio::test]
    async fn add_sheet_pin_takes_the_rotation_from_the_side_not_the_position() {
        // Negative control for the rotation write. Every other side case sits on
        // exactly one edge, so an implementation that inferred the side from the
        // position — never mind the argument — would pass all of them. A corner
        // belongs to two edges at once, so the same point has to produce a
        // different rotation depending on which edge the caller named, and only
        // an implementation that reads the argument can do that.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        // (130, 50) is the top-right corner of the default box: the right
        // edge's x and the top edge's y, both exactly.
        for (name, side, expected_rotation) in
            [("CORNER_R", "right", 0.0), ("CORNER_T", "top", 90.0)]
        {
            let result = handle_add_sheet_pin(
                &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                         "pin_name": name, "pin_type": "input",
                         "x": 130.0, "y": 50.0, "side": side }),
                &ctx,
            )
            .await
            .unwrap();
            assert!(!result.is_error, "{name} refused: {:?}", result.content);
            assert_eq!(
                pin_rotation(&root, name),
                Some(expected_rotation),
                "'{side}' at the shared corner must reach the file as {expected_rotation}"
            );
            assert_eq!(
                result_json(&result)["side"],
                json!(side),
                "the reported side must follow the written rotation"
            );
        }
    }

    #[tokio::test]
    async fn add_sheet_pin_reports_the_saved_position_not_the_requested_one() {
        // The schematic writer holds six decimal places, so a finer position
        // cannot reach the file intact. That is the one place where the saved
        // pin and the request differ observably, and it is what tells a response
        // derived from the file apart from one that restates its arguments.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        // Inside SHEET_PIN_EDGE_TOLERANCE_MM, so the edge guard accepts it —
        // the subject here is the response, not a refusal.
        let requested_x = 130.000_000_4_f64;
        let requested_y = 55.000_000_4_f64;
        let result = handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "FINE", "pin_type": "input",
                     "x": requested_x, "y": requested_y, "side": "right" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);

        let saved = saved_pin(&root, "FINE");
        assert_ne!(
            saved.at.x, requested_x,
            "the fixture proves nothing unless the file really does round the request"
        );
        assert_ne!(saved.at.y, requested_y);

        let body = result_json(&result);
        assert_eq!(
            body["x"],
            json!(saved.at.x),
            "x must be read back off the saved pin, got {body}"
        );
        assert_eq!(
            body["y"],
            json!(saved.at.y),
            "y must be read back off the saved pin, got {body}"
        );
        assert_ne!(body["x"], json!(requested_x), "x must not echo the request");
        assert_ne!(body["y"], json!(requested_y), "y must not echo the request");
    }

    #[tokio::test]
    async fn edit_sheet_pin_reports_the_saved_position_not_the_requested_one() {
        // Same control, one tool over: `edit_sheet_pin` built its summary from
        // the in-memory pin before the commit, which is the request by another
        // name.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "pin_type": "input",
                     "x": 130.0, "y": 55.0, "side": "right" }),
            &ctx,
        )
        .await
        .unwrap();

        let requested_x = 130.000_000_4_f64;
        let requested_y = 60.000_000_4_f64;
        let result = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "x": requested_x, "y": requested_y,
                     "side": "right" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);

        let saved = saved_pin(&root, "CLK");
        assert_ne!(
            saved.at.x, requested_x,
            "the fixture proves nothing unless the file really does round the request"
        );
        assert_ne!(saved.at.y, requested_y);

        let pin = &result_json(&result)["pin"];
        assert_eq!(pin["x"], json!(saved.at.x), "x must come off the saved pin");
        assert_eq!(pin["y"], json!(saved.at.y), "y must come off the saved pin");
        assert_ne!(pin["x"], json!(requested_x), "x must not echo the request");
        assert_ne!(pin["y"], json!(requested_y), "y must not echo the request");
        assert_eq!(pin["side"], json!("right"));
    }

    #[tokio::test]
    async fn edit_sheet_pin_reports_the_name_it_saved_under() {
        // A rename moves the pin the response describes, so the read-back has to
        // follow it. Reporting the old name would either fail to find the pin or
        // find a different one.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "OLD", "pin_type": "input",
                     "x": 130.0, "y": 55.0, "side": "right" }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "OLD", "new_name": "NEW", "pin_type": "output" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);

        let pin = &result_json(&result)["pin"];
        assert_eq!(pin["name"], json!("NEW"));
        assert_eq!(pin["pin_type"], json!("output"));
        assert_eq!(saved_pin(&root, "NEW").pin_type, "output");
    }

    #[tokio::test]
    async fn edit_sheet_pin_moves_a_pin_to_another_edge() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "pin_type": "input", "x": 130.0, "y": 55.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "x": 65.0, "y": 100.0, "side": "bottom" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(!result.is_error, "{:?}", result.content);
        let body = result_json(&result);
        assert_eq!(body["changed_fields"], json!(["position", "side"]));
        assert_eq!(body["pin"]["side"], json!("bottom"));
        assert_eq!(pin_rotation(&root, "CLK"), Some(270.0));
    }

    #[tokio::test]
    async fn edit_sheet_pin_judges_the_side_against_the_position_it_is_given() {
        // `side` and `x`+`y` in one call describe the pin's end state, so the
        // check has to run after the move, not against the position replaced.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "pin_type": "input", "x": 130.0, "y": 55.0 }),
            &ctx,
        )
        .await
        .unwrap();

        // The pin is on the right edge; the new position is on the top edge.
        // Judged against the old position this would refuse, and it must not.
        let ok = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "x": 65.0, "y": 50.0, "side": "top" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!ok.is_error, "{:?}", ok.content);
        assert_eq!(pin_rotation(&root, "CLK"), Some(90.0));

        // And the reverse: a move that lands off the named edge is refused.
        let refused = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "x": 65.0, "y": 60.0, "side": "top" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(refused.is_error, "a move off the named edge must refuse");
        assert_eq!(
            pin_rotation(&root, "CLK"),
            Some(90.0),
            "a refused edit leaves the pin as it was"
        );
    }

    #[tokio::test]
    async fn edit_sheet_pin_refuses_a_side_the_pin_is_not_already_on() {
        // `side` with no position: the pin does not move, so it has to already
        // be on that edge.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "pin_type": "input", "x": 130.0, "y": 55.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "side": "bottom" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error);
        assert_eq!(pin_rotation(&root, "CLK"), Some(0.0), "nothing was written");
    }

    #[tokio::test]
    async fn edit_sheet_pin_counts_side_on_its_own_as_a_change() {
        // `side` on its own is a legal one-field edit, not the "no fields to
        // change" refusal — and here it is a real one, moving the pin from the
        // right edge it defaulted to onto the left.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "pin_type": "input", "x": 50.0, "y": 60.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(!result.is_error, "{:?}", result.content);
        let body = result_json(&result);
        assert_eq!(body["changed_fields"], json!(["side"]));
        assert_eq!(body["requested_fields"], json!(["side"]));
        assert_eq!(body["changed"], json!(true));
        assert_eq!(pin_rotation(&root, "CLK"), Some(180.0));
    }

    #[tokio::test]
    async fn edit_sheet_pin_does_not_count_a_restated_side_as_a_change() {
        // `changed_fields` describes the delta that was saved, not the
        // arguments that were sent. A caller that sets `side` unconditionally
        // restates the edge the pin is already on, and reporting that as a
        // change would make the response say the file moved when it did not.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "pin_type": "input",
                     "x": 60.0, "y": 100.0, "side": "bottom" }),
            &ctx,
        )
        .await
        .unwrap();
        let before = std::fs::read(&root).unwrap();

        let result = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "CLK", "side": "bottom" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(!result.is_error, "{:?}", result.content);
        let body = result_json(&result);
        assert_eq!(
            body["changed_fields"],
            json!([]),
            "nothing differed, so nothing may be reported as changed"
        );
        assert_eq!(body["changed"], json!(false));
        assert_eq!(
            body["requested_fields"],
            json!(["side"]),
            "the request is still reported — it was made, it just changed nothing"
        );
        assert_eq!(body["pin"]["side"], json!("bottom"));
        assert!(
            std::fs::read(&root).unwrap() == before,
            "a no-op edit must not rewrite the file"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_stacks_along_a_top_or_bottom_edge() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        add_label(&child_path, "GND", "passive", 5.0, 10.0);

        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "top" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert_eq!(result_json(&result)["side"], json!("top"));

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("A").unwrap();
        for name in ["VIN", "GND"] {
            let pin = sheet.pin_by_name(name).unwrap();
            assert_eq!(pin.at.rotation, Some(90.0), "{name} must face the top edge");
            assert_eq!(pin.at.y, 50.0, "{name} must sit on the top edge itself");
        }
        // Stacked along the edge rather than piled on one point.
        assert_ne!(
            sheet.pin_by_name("VIN").unwrap().at.x,
            sheet.pin_by_name("GND").unwrap().at.x
        );
        assert!(
            sheet.pins.iter().all(|p| p.at.x >= 50.0),
            "a top-edge stack runs across the box from its left corner"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_keeps_placing_a_left_or_right_stack_down_the_edge() {
        // Scope test: it survives neutering the new guards, and exists because
        // the two old sides must land exactly where they always did.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        add_label(&child_path, "GND", "passive", 5.0, 10.0);

        handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("A").unwrap();
        assert_eq!(sheet.pin_by_name("VIN").unwrap().at.x, 50.0);
        assert_eq!(sheet.pin_by_name("VIN").unwrap().at.y, 52.54);
        assert_eq!(sheet.pin_by_name("GND").unwrap().at.y, 55.08);
        assert_eq!(sheet.pin_by_name("GND").unwrap().at.rotation, Some(180.0));
    }

    #[tokio::test]
    async fn import_sheet_pins_reports_no_side_when_it_saved_no_pin() {
        // The reported side is read off a pin the import actually wrote. An
        // import that wrote nothing has none to read, and has to say so rather
        // than assert the side it was asked for — the only case in which a
        // derived answer and an echoed one differ.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);

        handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "top" }),
            &ctx,
        )
        .await
        .unwrap();

        // Second pass: the only label already has a pin, so nothing is saved —
        // and a different side is asked for, so an echo would be visibly wrong.
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "bottom" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        let body = result_json(&result);
        assert_eq!(body["imported_pins"], json!([]));
        assert_eq!(body["skipped_existing"], json!(["VIN"]));
        assert_eq!(
            body["side"],
            serde_json::Value::Null,
            "an import that saved no pin has no side to report"
        );
    }

    /// Give a pin a rotation that names no edge — the shape a file written by
    /// something other than these tools can carry.
    fn set_pin_rotation(root: &Path, pin_name: &str, rotation: Option<f64>) {
        let mut sch = cse::Schematic::load(root).unwrap();
        sch.sheets
            .by_name_mut("A")
            .unwrap()
            .pin_by_name_mut(pin_name)
            .unwrap()
            .at
            .rotation = rotation;
        sch.overwrite().unwrap();
    }

    #[tokio::test]
    async fn import_sheet_pins_counts_a_pin_whose_rotation_names_no_edge() {
        // Counting only the pins on the selected edge is more precise than
        // counting every pin on the sheet, and precision cost a safety margin
        // the blunt count had by accident: a pin whose rotation names no edge
        // belongs to no edge under that filter, so the stack walks over it.
        // If we cannot tell which edge a pin is on, we have to assume it could
        // be this one — stacking further out is safe, stacking over it is not.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "ODD", "pin_type": "passive",
                     "x": 50.0, "y": 52.54, "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        // Exactly where the first imported left-edge pin would otherwise land.
        set_pin_rotation(&root, "ODD", None);

        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("A").unwrap();
        let vin = sheet.pin_by_name("VIN").unwrap();
        let odd = sheet.pin_by_name("ODD").unwrap();
        assert_ne!(
            (vin.at.x, vin.at.y),
            (odd.at.x, odd.at.y),
            "an import must not stack over a pin whose edge it cannot determine"
        );
        assert_eq!(
            vin.at.y, 55.08,
            "the unattributable pin has to occupy a slot, so the import starts at the next one"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_refuses_a_left_edge_import_that_runs_past_the_corner() {
        // The sheet box is 80 x 50 mm, so its left edge holds 19 pins at
        // 2.54 mm. The nineteenth is the last that fits; the twentieth lands at
        // y = 100.8, past the corner at y = 100, and KiCad would pull it back
        // onto the corner. The import has to refuse before writing any of it.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        let child_path = tmp.path().join("a.kicad_sch");
        for n in 0..19 {
            add_label(
                &child_path,
                &format!("NET{n}"),
                "passive",
                5.0,
                5.0 + n as f64,
            );
        }

        // A full edge is not an overflowing one: all nineteen must land.
        let filled = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!filled.is_error, "{:?}", filled.content);
        let parent = cse::Schematic::load(&root).unwrap();
        assert_eq!(parent.sheets.by_name("A").unwrap().pins.len(), 19);
        assert_eq!(
            parent
                .sheets
                .by_name("A")
                .unwrap()
                .pin_by_name("NET18")
                .unwrap()
                .at
                .y,
            98.26,
            "the last pin that fits sits 2.54 mm short of the corner"
        );

        // One more label, and the edge is out of room.
        add_label(&child_path, "ONE_TOO_MANY", "passive", 5.0, 30.0);
        let before = std::fs::read(&root).unwrap();

        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error, "an import past the corner must refuse");
        let message = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        assert!(
            message.contains("'left' edge")
                && message.contains("19 sheet pins")
                && message.contains("ONE_TOO_MANY"),
            "the refusal must name the edge, its capacity and the pin that did not fit, got: \
             {message}"
        );
        assert!(
            std::fs::read(&root).unwrap() == before,
            "a refused import must leave the file byte-identical"
        );
        let after = cse::Schematic::load(&root).unwrap();
        let sheet = after.sheets.by_name("A").unwrap();
        assert_eq!(sheet.pins.len(), 19, "no pin was written");
        assert!(
            sheet.pin_by_name("ONE_TOO_MANY").is_none(),
            "the overflowing pin must not be on the sheet"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_refuses_a_top_edge_import_that_runs_past_the_corner() {
        // Same failure one axis over: the 80 mm top edge holds 31 pins, so the
        // thirty-second lands at x = 131.28 against a corner at x = 130. This
        // one overflows from an empty sheet, so a loop that wrote as it went
        // would leave thirty-one pins behind — the assertion below is that the
        // file is untouched, not merely that an error came back.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        let child_path = tmp.path().join("a.kicad_sch");
        for n in 0..32 {
            add_label(
                &child_path,
                &format!("BUS{n}"),
                "passive",
                5.0,
                5.0 + n as f64,
            );
        }
        let before = std::fs::read(&root).unwrap();

        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "top" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error, "an import past the corner must refuse");
        let message = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        assert!(
            message.contains("'top' edge")
                && message.contains("31 sheet pins")
                && message.contains("is empty"),
            "the refusal must name the edge and its capacity, got: {message}"
        );
        assert!(
            std::fs::read(&root).unwrap() == before,
            "a refused import must leave the file byte-identical"
        );
        assert_eq!(
            cse::Schematic::load(&root)
                .unwrap()
                .sheets
                .by_name("A")
                .unwrap()
                .pins
                .len(),
            0,
            "not one of the thirty-two pins was written"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_stacks_below_the_pins_already_on_that_edge() {
        // The stack used to start below *every* pin on the sheet, so pins on
        // one edge pushed the next import down another edge and eventually off
        // the end of it. Only the pins carrying this edge's rotation count.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        for (name, y) in [("R0", 60.0), ("R1", 70.0), ("R2", 80.0)] {
            handle_add_sheet_pin(
                &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                         "pin_name": name, "pin_type": "input",
                         "x": 130.0, "y": y, "side": "right" }),
                &ctx,
            )
            .await
            .unwrap();
        }
        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);

        handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        let parent = cse::Schematic::load(&root).unwrap();
        let vin = parent
            .sheets
            .by_name("A")
            .unwrap()
            .pin_by_name("VIN")
            .unwrap()
            .clone();
        assert_eq!(vin.at.x, 50.0);
        assert_eq!(
            vin.at.y, 52.54,
            "the left edge is empty, so the first imported pin takes its first slot"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_starts_after_the_furthest_pin_on_a_sparse_edge() {
        // The next slot came from the *count* of pins on the edge, not from how
        // far down the edge they actually reach. Two pins in slots 1 and 3 count
        // as two, so the import took slot 3 and landed on top of the second one.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        for (name, y) in [("A1", 52.54), ("A3", 57.62)] {
            handle_add_sheet_pin(
                &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                         "pin_name": name, "pin_type": "input",
                         "x": 50.0, "y": y, "side": "left" }),
                &ctx,
            )
            .await
            .unwrap();
        }
        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);

        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("A").unwrap();
        let vin = sheet.pin_by_name("VIN").unwrap();
        let a3 = sheet.pin_by_name("A3").unwrap();
        assert_ne!(
            (vin.at.x, vin.at.y),
            (a3.at.x, a3.at.y),
            "an import must not stack over a pin already on the selected edge"
        );
        assert_eq!(
            vin.at.y, 60.16,
            "the stack continues after the furthest pin on the edge, not after the count of them"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_reads_a_slot_the_division_cannot_represent_exactly() {
        // Deriving a slot from a coordinate is a division, and the spacing does
        // not divide cleanly in binary: (62.7 - 50.0) / 2.54 is 5.000000000000001,
        // so rounding outward without a tolerance reads slot 5 as slot 6 and the
        // import skips a slot. It goes wrong at slots 5, 10, 12, 13, 17, 24, 26
        // and 31 within one sheet; the other tests here sit on 1, 3 and 19, where
        // the error happens to fall the harmless way, so none of them can see it.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "FIFTH", "pin_type": "input",
                     "x": 50.0, "y": 62.7, "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);

        let parent = cse::Schematic::load(&root).unwrap();
        let vin = parent
            .sheets
            .by_name("A")
            .unwrap()
            .pin_by_name("VIN")
            .unwrap()
            .clone();
        assert_eq!(
            vin.at.y, 65.24,
            "a pin on slot 5 must be read as slot 5, so the import takes slot 6"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_ignores_a_pin_the_sheet_shrank_away_from() {
        // `edit_sheet` resizes a sheet without moving its pins, so shrinking one
        // strands them past the new corner. Such a pin names the edge but is not
        // on it, and measuring it would report the edge filled through a slot it
        // no longer has — refusing an import onto an edge that holds no valid pin
        // at all. Its coordinate still blocks a slot, and so does the corner
        // KiCad would clamp it to; here both are off the shortened edge, so the
        // import correctly starts at the first slot.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "DEEP", "pin_type": "input",
                     "x": 50.0, "y": 98.26, "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        // The 50 mm left edge becomes a 20 mm one; DEEP is now off the box.
        handle_edit_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "width": 80.0, "height": 20.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(
            !result.is_error,
            "a pin the sheet shrank away from must not refuse the import: {:?}",
            result.content
        );

        let parent = cse::Schematic::load(&root).unwrap();
        let vin = parent
            .sheets
            .by_name("A")
            .unwrap()
            .pin_by_name("VIN")
            .unwrap()
            .clone();
        assert_eq!(
            vin.at.y, 52.54,
            "the stranded pin cannot say where the stack ends, and the slots it and its clamp \
             point occupy are both off the shortened edge, so the first slot is genuinely free"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_names_the_free_slots_when_one_outlying_pin_fills_the_edge() {
        // Continuing after the furthest pin is what #514's review asked for, and
        // it has a consequence worth stating: one pin parked on the last slot
        // fills the edge "through" that slot while every slot before it is free,
        // so the import refuses where it used to place pins into the gap. The
        // behaviour is intended; sending that caller to `edit_sheet` would not be.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "LAST", "pin_type": "input",
                     "x": 50.0, "y": 98.26, "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(result.is_error, "the edge is filled through its last slot");

        let message = format!("{:?}", result.content);
        assert!(
            message.contains("18 slot(s) before it are empty"),
            "the refusal must say the slots below the outlying pin are free: {message}"
        );
        assert!(
            message.contains("moving or deleting the outlying pin"),
            "and must name the remedy that actually applies: {message}"
        );

        let parent = cse::Schematic::load(&root).unwrap();
        assert_eq!(
            parent.sheets.by_name("A").unwrap().pins.len(),
            1,
            "no pin was written"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_does_not_walk_onto_a_pin_whose_rotation_names_no_edge() {
        // The reserve used to be a COUNT. It stepped the stack past one slot per
        // unattributable pin, wherever that pin actually sat, so a single-label
        // import cleared it and a multi-label import walked straight over it.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "ODD", "pin_type": "passive",
                     "x": 50.0, "y": 62.7, "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        set_pin_rotation(&root, "ODD", None);

        let child_path = tmp.path().join("a.kicad_sch");
        for n in ["N1", "N2", "N3", "N4", "N5"] {
            add_label(&child_path, n, "input", 5.0, 5.0);
        }
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("A").unwrap();
        assert_eq!(sheet.pins.len(), 6, "all five labels were imported");
        let odd = sheet.pin_by_name("ODD").unwrap().clone();
        let on_top: Vec<_> = sheet
            .pins
            .iter()
            .filter(|p| p.name != "ODD" && (p.at.x, p.at.y) == (odd.at.x, odd.at.y))
            .map(|p| p.name.clone())
            .collect();
        assert!(
            on_top.is_empty(),
            "an import must step over the pin at ({}, {}), not onto it: {:?}",
            odd.at.x,
            odd.at.y,
            on_top
        );
    }

    #[tokio::test]
    async fn sheet_pin_edge_capacity_counts_an_exact_multiple_span() {
        // (50.0 + 5.08) - 50.0 is 5.079999999999998, so an untoleranced floor()
        // reads a two-slot edge as one. The undercount decides which pins count
        // as being on the edge, so it stranded a valid pin and let an import
        // write over it.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_edit_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "width": 80.0, "height": 5.08 }),
            &ctx,
        )
        .await
        .unwrap();
        let parent = cse::Schematic::load(&root).unwrap();
        let sheet_box = SheetBox::of(parent.sheets.by_name("A").unwrap());
        assert_eq!(
            sheet_pin_edge_capacity(sheet_box, "left"),
            2,
            "a 5.08 mm edge is exactly two slots"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_does_not_overwrite_a_pin_on_an_exact_multiple_edge() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_edit_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "width": 80.0, "height": 5.08 }),
            &ctx,
        )
        .await
        .unwrap();
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "LAST", "pin_type": "input",
                     "x": 50.0, "y": 55.08, "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        let before = std::fs::read(&root).unwrap();
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("A").unwrap();
        let last = sheet.pin_by_name("LAST").unwrap().clone();
        if let Some(vin) = sheet.pin_by_name("VIN") {
            assert_ne!(
                (vin.at.x, vin.at.y),
                (last.at.x, last.at.y),
                "the last slot is occupied, so the import must not take it"
            );
        } else {
            assert!(result.is_error, "an import that wrote nothing must say why");
            assert_eq!(
                std::fs::read(&root).unwrap(),
                before,
                "a refused import must leave the file byte-identical"
            );
        }
    }

    #[tokio::test]
    async fn import_sheet_pins_blocks_the_slot_a_stranded_pin_will_be_clamped_onto() {
        // A pin past the end of an edge does not stay there — KiCad pulls it back
        // to the corner. On an edge whose length is an exact number of slots that
        // corner IS a slot, so the stranded pin's own coordinate is not the only
        // one an import has to avoid. Here the edge becomes 5.08 mm (two slots)
        // with a pin at y = 60 left outside it, which clamps onto slot 2.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "STRANDED", "pin_type": "input",
                     "x": 50.0, "y": 60.0, "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        handle_edit_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "width": 80.0, "height": 5.08 }),
            &ctx,
        )
        .await
        .unwrap();

        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "ONE", "input", 5.0, 5.0);
        add_label(&child_path, "TWO", "input", 5.0, 5.0);
        let before = std::fs::read(&root).unwrap();
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();

        // Only slot 1 is free: slot 2 is where the stranded pin will be clamped.
        // Two labels therefore cannot both fit, and the import refuses entire.
        assert!(
            result.is_error,
            "slot 2 belongs to the pin KiCad will clamp back onto the corner"
        );
        assert_eq!(
            std::fs::read(&root).unwrap(),
            before,
            "a refused import must leave the file byte-identical"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_survives_a_sheet_with_a_negative_size() {
        // A backwards span is no longer reachable through `edit_sheet` — it
        // refuses a non-positive size — but a file written by an older Konnect,
        // by hand, or by another tool can still carry one, so the guard still
        // has a job. Turning a coordinate into a slot must not assert on the
        // bound order: a panic here takes the server down, where an error or a
        // placement does not.
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;
        let added = handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A",
                     "pin_name": "P", "pin_type": "input",
                     "x": 50.0, "y": 60.0, "side": "left" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!added.is_error, "the pin must exist before the resize");
        // Invert the span in the file itself, and prove the inversion landed.
        // The previous version of this test asked `edit_sheet` to do it and
        // discarded the result; once that call began refusing, the sheet stayed
        // rectangular and this test passed while exercising nothing.
        let written = std::fs::read_to_string(&root).unwrap();
        let inverted = written.replace("(size 80 50)", "(size 80 -20)");
        assert_ne!(
            inverted, written,
            "fixture: the sheet's size literal was not found, so the span was never inverted"
        );
        std::fs::write(&root, &inverted).unwrap();
        assert_eq!(
            cse::Schematic::load(&root)
                .unwrap()
                .sheets
                .by_name("A")
                .unwrap()
                .height,
            -20.0,
            "fixture: the sheet must read back with a backwards span"
        );

        let child_path = tmp.path().join("a.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "left" }),
            &ctx,
        )
        .await;
        assert!(
            result.is_ok(),
            "a backwards span must not panic — it is a malformed box, not a crash"
        );
    }

    #[tokio::test]
    async fn import_sheet_pins_refuses_a_side_that_is_not_an_edge() {
        let tmp = TempDir::new().unwrap();
        let ctx = test_ctx();
        let root = sheet_for_pins(&tmp, &ctx).await;

        let result = handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "side": "middle" }),
            &ctx,
        )
        .await
        .unwrap();

        assert!(result.is_error);
    }

    #[tokio::test]
    async fn add_sheet_pin_rejects_invalid_pin_type() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "VCC", "pin_type": "not_a_type", "x": 90.0, "y": 55.0 }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn edit_sheet_pin_renames_and_retypes() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "VCC", "pin_type": "input", "x": 90.0, "y": 55.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "VCC", "new_name": "VDD", "pin_type": "output" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);

        let parent = cse::Schematic::load(&root).unwrap();
        let sheet = parent.sheets.by_name("A").unwrap();
        assert!(sheet.pin_by_name("VCC").is_none());
        let renamed = sheet.pin_by_name("VDD").unwrap();
        assert_eq!(renamed.pin_type, "output");
    }

    #[tokio::test]
    async fn edit_sheet_pin_with_no_fields_errors() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "VCC", "pin_type": "input", "x": 90.0, "y": 55.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_edit_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "VCC" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn delete_sheet_pin_removes_it() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "VCC", "pin_type": "input", "x": 90.0, "y": 55.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_delete_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "VCC" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(!result.is_error);
        // The child sheet is blank.
        let body = result_json(&result);
        assert_eq!(body["child_sheet"]["has_matching_label"], false);

        let parent = cse::Schematic::load(&root).unwrap();
        assert!(parent
            .sheets
            .by_name("A")
            .unwrap()
            .pin_by_name("VCC")
            .is_none());
    }

    const WIRE: &str = "17000000-0000-4000-8000-000000000001";
    const SECOND_WIRE: &str = "17000000-0000-4000-8000-000000000002";
    const LABEL: &str = "17000000-0000-4000-8000-000000000003";

    fn drawn(tag: &str, uuid: &str, (x1, y1): (f64, f64), (x2, y2): (f64, f64)) -> String {
        format!(
            "\t({tag}\n\t\t(pts\n\t\t\t(xy {x1} {y1}) (xy {x2} {y2})\n\t\t)\n\t\t(stroke\n\t\t\t(width 0)\n\t\t\t(type default)\n\t\t)\n\t\t(uuid \"{uuid}\")\n\t)\n"
        )
    }

    /// The KiCad-saved sheet with pins A at (101.6, 106.68) and B at
    /// (152.4, 106.68), plus `items`, and its child when `with_child`.
    async fn delete_pin_a(items: &str, with_child: bool) -> (Value, String, String) {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("root.kicad_sch");
        let source = include_str!("../../tests/fixtures/sheet_pin_edges/sheet_pin_edges.kicad_sch")
            .replace("\r\n", "\n")
            .replacen("\t(sheet\n", &format!("{items}\t(sheet\n"), 1);
        std::fs::write(&root, &source).unwrap();
        let child = tmp.path().join("child.kicad_sch");
        let child_source = include_str!("../../tests/fixtures/sheet_pin_edges/child.kicad_sch");
        if with_child {
            std::fs::write(&child, child_source).unwrap();
        }
        let result = handle_delete_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "child", "pin_name": "A" }),
            &test_ctx(),
        )
        .await
        .unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        if with_child {
            assert_eq!(std::fs::read_to_string(&child).unwrap(), child_source);
        }
        let after = std::fs::read_to_string(&root).unwrap();
        (result_json(&result), source, after)
    }

    #[tokio::test]
    async fn delete_sheet_pin_reports_the_wire_and_child_label_it_leaves() {
        let wire = drawn("wire", WIRE, (101.6, 106.68), (88.9, 106.68));
        let (body, before, after) = delete_pin_a(&wire, true).await;

        assert_eq!(body["deleted_pin"], "A");
        // The wire's far end was floating before the call: only the end the
        // pin held is this call's doing.
        assert_eq!(
            body["dangling_wires"],
            json!([{
                "uuid": WIRE,
                "kind": "wire",
                "x1": 101.6, "y1": 106.68, "x2": 88.9, "y2": 106.68,
                "dangling_at": { "x": 101.6, "y": 106.68 }
            }])
        );
        assert_eq!(body["unconnected_labels"], json!([]));
        assert_eq!(body["child_sheet"]["file"], "child.kicad_sch");
        assert_eq!(body["child_sheet"]["has_matching_label"], true);
        let labels = body["child_sheet"]["matching_labels"].as_array().unwrap();
        assert_eq!(labels.len(), 1);
        assert_eq!(labels[0]["x"], 97.79);
        assert_eq!(labels[0]["y"], 101.6);

        // Nothing but the pin went. The sheet block itself is reserialized
        // (#7), so compare its pins and everything around it.
        let model = cse::Schematic::from_source("root.kicad_sch", after.clone()).unwrap();
        let pins = &model.sheets.by_name("child").unwrap().pins;
        assert_eq!(
            pins.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["B"]
        );
        let around_sheet = |source: &str| {
            let start = source.find("\t(sheet\n").unwrap();
            let end = start + source[start..].find("\n\t)").unwrap();
            (source[..start].to_owned(), source[end..].to_owned())
        };
        assert_eq!(around_sheet(&after), around_sheet(&before));
    }

    #[tokio::test]
    async fn delete_sheet_pin_does_not_report_a_wire_end_something_else_holds() {
        // Two wires meet at the pin, so each still ends on the other.
        let corner = drawn("wire", WIRE, (101.6, 106.68), (88.9, 106.68))
            + &drawn("wire", SECOND_WIRE, (101.6, 106.68), (101.6, 88.9));
        // A wire that never touched the pin floats at both ends.
        let elsewhere = drawn("wire", WIRE, (25.4, 25.4), (50.8, 25.4));
        for items in ["", corner.as_str(), elsewhere.as_str()] {
            let (body, ..) = delete_pin_a(items, true).await;
            assert_eq!(body["dangling_wires"], json!([]), "{items}");
        }
    }

    #[tokio::test]
    async fn delete_sheet_pin_reports_a_bus_and_a_label_that_sat_on_the_pin() {
        let bus = drawn("bus", WIRE, (88.9, 106.68), (101.6, 106.68));
        let (body, ..) = delete_pin_a(&bus, true).await;
        assert_eq!(body["dangling_wires"][0]["uuid"], WIRE);
        assert_eq!(body["dangling_wires"][0]["kind"], "bus");
        assert_eq!(
            body["dangling_wires"][0]["dangling_at"],
            json!({ "x": 101.6, "y": 106.68 })
        );

        let label =
            format!("\t(label \"SENSE\"\n\t\t(at 101.6 106.68 180)\n\t\t(uuid \"{LABEL}\")\n\t)\n");
        let (body, ..) = delete_pin_a(&label, true).await;
        assert_eq!(body["dangling_wires"], json!([]));
        assert_eq!(
            body["unconnected_labels"],
            json!([{ "uuid": LABEL, "net": "SENSE", "x": 101.6, "y": 106.68 }])
        );
    }

    /// An unreadable child is unknown, which is not the same as "no label".
    #[tokio::test]
    async fn delete_sheet_pin_says_when_the_child_sheet_could_not_be_checked() {
        let (body, ..) = delete_pin_a("", false).await;
        assert_eq!(body["child_sheet"]["has_matching_label"], json!(null));
        assert!(body["child_sheet"]["error"].is_string(), "{body}");
    }

    #[tokio::test]
    async fn delete_sheet_pin_not_found_errors() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "a.kicad_sch", "sheet_name": "A" }),
            &ctx,
        )
        .await
        .unwrap();

        let result = handle_delete_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "A", "pin_name": "Nope" }),
            &ctx,
        )
        .await
        .unwrap();
        assert!(result.is_error);
    }

    #[tokio::test]
    async fn validate_sheet_pins_reports_mismatches() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "power.kicad_sch", "sheet_name": "Power" }),
            &ctx,
        )
        .await
        .unwrap();
        let child_path = tmp.path().join("power.kicad_sch");
        // Label with no pin, and (below) a pin with no label — deliberate mismatch.
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        handle_add_sheet_pin(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "Power", "pin_name": "GND", "pin_type": "passive", "x": 130.0, "y": 55.0 }),
            &ctx,
        )
        .await
        .unwrap();

        let result =
            handle_validate_sheet_pins(&json!({ "schematic": root.display().to_string() }), &ctx)
                .await
                .unwrap();
        assert!(!result.is_error);

        let text = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        let report: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(report["issue_count"], 1);
        let issue = &report["issues"][0];
        assert_eq!(issue["sheet"], "Power");
        assert!(issue["labels_without_pins"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "VIN"));
        assert!(issue["pins_without_labels"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "GND"));
    }

    #[tokio::test]
    async fn validate_sheet_pins_reports_no_issues_when_synced() {
        let tmp = TempDir::new().unwrap();
        let root = blank_schematic(tmp.path(), "root.kicad_sch");
        let ctx = test_ctx();
        handle_add_hierarchical_sheet(
            &json!({ "schematic": root.display().to_string(), "sheet_file": "power.kicad_sch", "sheet_name": "Power" }),
            &ctx,
        )
        .await
        .unwrap();
        let child_path = tmp.path().join("power.kicad_sch");
        add_label(&child_path, "VIN", "input", 5.0, 5.0);
        handle_import_sheet_pins(
            &json!({ "schematic": root.display().to_string(), "sheet_name": "Power" }),
            &ctx,
        )
        .await
        .unwrap();

        let result =
            handle_validate_sheet_pins(&json!({ "schematic": root.display().to_string() }), &ctx)
                .await
                .unwrap();
        let text = match &result.content[0] {
            crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
            _ => panic!("expected text content"),
        };
        let report: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(report["issue_count"], 0);
    }

    fn real_hierarchy_fixture(dir: &Path) -> PathBuf {
        let path = dir.join("probe.kicad_sch");
        std::fs::write(
            &path,
            include_str!("../../tests/fixtures/junction_sheet_pin.kicad_sch"),
        )
        .unwrap();
        path
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hierarchy_handlers_refuse_bad_prospective_results_without_writing() {
        let tmp = TempDir::new().unwrap();
        let root = real_hierarchy_fixture(tmp.path());
        let ctx = test_ctx();
        let before = std::fs::read_to_string(&root).unwrap();
        HIERARCHY_PROSPECTIVE_FAULT.with(|fault| {
            *fault.borrow_mut() = Some(HierarchyProspectiveFault::Replace {
                from: "(at 75 80)".to_owned(),
                to: "(at 76 80)".to_owned(),
            });
        });
        let refusal = handle_move_sheet(
            &json!({
                "schematic": root.display().to_string(),
                "sheet_name": "test",
                "x": 75.0,
                "y": 80.0,
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(
            extract_error_kind(&refusal).as_deref(),
            Some("stale_target")
        );
        assert_eq!(
            std::fs::read_to_string(&root).unwrap(),
            before,
            "move_sheet must leave the real KiCad file byte-identical"
        );

        let deleted_sheet = cse::Schematic::load(&root)
            .unwrap()
            .sheets
            .by_name("test")
            .unwrap()
            .to_sexp();
        HIERARCHY_PROSPECTIVE_FAULT.with(|fault| {
            *fault.borrow_mut() = Some(HierarchyProspectiveFault::RestoreDeletedSheet(
                cse::sexp::writer::write(&deleted_sheet),
            ));
        });
        let refusal = handle_delete_sheet(
            &json!({
                "schematic": root.display().to_string(),
                "sheet_name": "test",
            }),
            &ctx,
        )
        .await
        .unwrap();
        assert_eq!(
            extract_error_kind(&refusal).as_deref(),
            Some("stale_target")
        );
        assert_eq!(
            std::fs::read_to_string(&root).unwrap(),
            before,
            "delete_sheet must leave the real KiCad file byte-identical"
        );
    }
}

#[cfg(test)]
mod page_tests {
    use super::{tools, PAPER_SIZES};
    use crate::tools::ToolContext;
    use serde_json::json;
    use std::io::Write;
    use std::sync::Arc;

    async fn set_page(body: &str, size: &str, portrait: bool) -> String {
        let mut f = tempfile::NamedTempFile::with_suffix(".kicad_sch").unwrap();
        f.write_all(body.as_bytes()).unwrap();
        f.flush().unwrap();
        let def = tools()
            .into_iter()
            .find(|t| t.name == "set_schematic_page")
            .unwrap();
        let cfg = crate::tools::ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: false,
        };
        let ctx = Arc::new(ToolContext::new(
            cfg,
            Arc::new(crate::router::ToolRouter::new()),
        ));
        let args = json!({
            "schematic": f.path().to_str().unwrap(),
            "size": size, "portrait": portrait
        });
        (def.handler)(&args, ctx).await.unwrap();
        std::fs::read_to_string(f.path()).unwrap()
    }

    const WITH_PAPER: &str =
        "(kicad_sch\n  (version 20260306)\n  (uuid \"root\")\n  (paper \"A4\")\n  (symbol)\n)\n";
    const NO_PAPER: &str = "(kicad_sch\n  (version 20260306)\n  (uuid \"root\")\n  (symbol)\n)\n";

    #[tokio::test]
    async fn replaces_an_existing_paper_node() {
        let out = set_page(WITH_PAPER, "A2", false).await;
        assert!(out.contains("(paper \"A2\")"), "got {out}");
        assert!(!out.contains("A4"), "old size must be gone: {out}");
        assert_eq!(out.matches("(paper").count(), 1);
    }

    /// A sheet written without a paper node — KiCad treats it as A4 — takes the
    /// new one in the header, before any element.
    #[tokio::test]
    async fn inserts_when_absent_and_stays_in_the_header() {
        let out = set_page(NO_PAPER, "A3", false).await;
        assert!(out.contains("(paper \"A3\")"), "got {out}");
        assert!(out.find("(paper").unwrap() < out.find("(symbol").unwrap());
    }

    #[tokio::test]
    async fn portrait_is_marked_on_the_node() {
        let out = set_page(WITH_PAPER, "A3", true).await;
        assert!(out.contains("(paper \"A3\" portrait)"), "got {out}");
    }

    #[tokio::test]
    async fn unknown_size_leaves_the_file_alone() {
        let out = set_page(WITH_PAPER, "A9", false).await;
        assert!(
            out.contains("(paper \"A4\")"),
            "must not have written: {out}"
        );
    }

    #[test]
    fn paper_table_is_landscape_and_unique() {
        let mut names: Vec<_> = PAPER_SIZES.iter().map(|(n, _, _)| *n).collect();
        let count = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), count, "duplicate paper size name");
        for (n, w, h) in PAPER_SIZES {
            assert!(w > h, "{n} is listed portrait; the table is landscape");
        }
    }
}

/// `move_sheet_file` on a hierarchy with sheets in several folders and a board
/// (see `tests/fixtures/sheet_files_kicad10/README.md`).
#[cfg(test)]
mod move_sheet_file_tests {
    use super::*;
    use crate::tools::pcb_board::board_mock::{ctx_talking_to, spawn_kicad_holding_board};
    use crate::tools::sheet_files::fixture::{board_sheetfiles, copy_to, project, read, snapshot};
    use crate::tools::sheet_files::rewrite_hook;

    async fn call(
        dir: &Path,
        ctx: &ToolContext,
        sheet: &str,
        new_file: &str,
        dry_run: bool,
    ) -> anyhow::Result<CallToolResult> {
        handle_move_sheet_file(
            &json!({ "schematic": dir.join(sheet), "new_file": new_file, "dry_run": dry_run }),
            ctx,
        )
        .await
    }

    async fn moved(dir: &Path, sheet: &str, new_file: &str) -> Value {
        let result = call(dir, &ctx_talking_to(String::new()), sheet, new_file, false)
            .await
            .unwrap();
        assert!(!result.is_error, "{result:?}");
        body(&result)
    }

    fn body(result: &CallToolResult) -> Value {
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("expected text");
        };
        serde_json::from_str(text).unwrap()
    }

    fn sheetfiles(sheet: &Path) -> Vec<String> {
        read(sheet)
            .lines()
            .filter_map(|line| line.trim().strip_prefix("(property \"Sheetfile\" \""))
            .map(|rest| rest.trim_end_matches('"').to_owned())
            .collect()
    }

    fn on_board(dir: &Path) -> Vec<String> {
        board_sheetfiles(&read(&dir.join("demo.kicad_pcb")))
            .into_iter()
            .map(|(reference, file)| format!("{reference} {file}"))
            .collect()
    }

    #[tokio::test]
    async fn moving_a_shared_sheet_updates_both_symbols_and_the_board() {
        let tmp = project();
        let dir = tmp.path();
        let (sheet, root) = (
            read(&dir.join("strip.kicad_sch")),
            read(&dir.join("demo.kicad_sch")),
        );
        let result = moved(dir, "strip.kicad_sch", "sheets/audio/channel.kicad_sch").await;

        assert!(!dir.join("strip.kicad_sch").exists());
        assert_eq!(read(&dir.join("sheets/audio/channel.kicad_sch")), sheet);
        assert_eq!(
            read(&dir.join("demo.kicad_sch"))
                .replace("sheets/audio/channel.kicad_sch", "strip.kicad_sch"),
            root,
            "only the Sheetfile text may change"
        );
        assert_eq!(
            sheetfiles(&dir.join("demo.kicad_sch")),
            [
                "sub/mid.kicad_sch",
                "sheets/audio/channel.kicad_sch",
                "sheets/audio/channel.kicad_sch"
            ]
        );
        assert_eq!(
            on_board(dir),
            [
                "R1 demo.kicad_sch",
                "R2 sub/mid.kicad_sch",
                "R3 deep/leaf.kicad_sch",
                "R4 sheets/audio/channel.kicad_sch",
                "R5 sheets/audio/channel.kicad_sch"
            ]
        );
        assert_eq!(result["moved"], true);
        assert_eq!(result["board"]["footprints_updated"], 2);
        assert_eq!(result["to"], "sheets/audio/channel.kicad_sch");
    }

    /// The sheets below the moved one are named relative to it.
    #[tokio::test]
    async fn moving_a_parent_keeps_its_nested_sheet_reachable() {
        let tmp = project();
        let dir = tmp.path();
        moved(dir, "sub/mid.kicad_sch", "top/mid.kicad_sch").await;
        assert_eq!(
            sheetfiles(&dir.join("top/mid.kicad_sch")),
            ["../sub/deep/leaf.kicad_sch"]
        );
        // KiCad's netlist gives R3 the nested symbol's text, unchanged.
        assert_eq!(
            on_board(dir)[1..3],
            ["R2 top/mid.kicad_sch", "R3 ../sub/deep/leaf.kicad_sch"]
        );
    }

    #[tokio::test]
    async fn moving_a_nested_sheet_names_it_relative_to_its_parent() {
        let tmp = project();
        let dir = tmp.path();
        moved(dir, "sub/deep/leaf.kicad_sch", "leaf.kicad_sch").await;
        assert_eq!(
            sheetfiles(&dir.join("sub/mid.kicad_sch")),
            ["../leaf.kicad_sch"]
        );
        assert_eq!(on_board(dir)[2], "R3 ../leaf.kicad_sch");
    }

    /// Renaming in place leaves the nested reference spelled as it was.
    #[tokio::test]
    async fn renaming_in_place_leaves_the_sheets_below_alone() {
        let tmp = project();
        let dir = tmp.path();
        let mid = read(&dir.join("sub/mid.kicad_sch"));
        moved(dir, "sub/mid.kicad_sch", "sub/power.kicad_sch").await;
        assert_eq!(read(&dir.join("sub/power.kicad_sch")), mid);
        assert_eq!(on_board(dir)[1], "R2 sub/power.kicad_sch");
    }

    /// The state of the original report: the sheet was moved by hand and
    /// repointed, and the board was left behind.
    #[tokio::test]
    async fn naming_the_current_path_brings_the_board_up_to_date() {
        let tmp = project();
        let dir = tmp.path();
        let board = dir.join("demo.kicad_pcb");
        std::fs::write(
            &board,
            read(&board).replace("sub/mid.kicad_sch", "mid.kicad_sch"),
        )
        .unwrap();
        let result = moved(dir, "sub/mid.kicad_sch", "sub/mid.kicad_sch").await;
        assert_eq!(result["moved"], false);
        assert_eq!(result["board"]["footprints_updated"], 1);
        assert_eq!(on_board(dir)[1], "R2 sub/mid.kicad_sch");
        // And again, with nothing left to do.
        let before = snapshot(dir);
        moved(dir, "sub/mid.kicad_sch", "sub/mid.kicad_sch").await;
        assert_eq!(snapshot(dir), before);
    }

    #[tokio::test]
    async fn the_dry_run_reports_the_same_changes_and_makes_none() {
        let tmp = project();
        let dir = tmp.path();
        let before = snapshot(dir);
        let ctx = ctx_talking_to(String::new());
        let args = ("sub/mid.kicad_sch", "new/mid.kicad_sch");
        let planned = body(&call(dir, &ctx, args.0, args.1, true).await.unwrap());
        assert_eq!(snapshot(dir), before);
        let done = moved(dir, args.0, args.1).await;
        for field in ["from", "to", "sheets_updated", "board", "blocked_by"] {
            assert_eq!(planned[field], done[field], "{field}");
        }
        assert_eq!(planned["sheets_updated"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn refusals_leave_the_project_alone() {
        let tmp = project();
        let dir = tmp.path();
        let before = snapshot(dir);
        let ctx = ctx_talking_to(String::new());
        for (sheet, new_file, kind) in [
            ("strip.kicad_sch", "sub/mid.kicad_sch", "conflict"),
            ("strip.kicad_sch", "../strip.kicad_sch", "invalid_argument"),
            ("strip.kicad_sch", "sheets/", "invalid_argument"),
            ("demo.kicad_sch", "root.kicad_sch", "invalid_argument"),
            ("absent.kicad_sch", "a.kicad_sch", "file_not_found"),
        ] {
            let result = call(dir, &ctx, sheet, new_file, false).await.unwrap();
            assert!(result.is_error, "{sheet} -> {new_file}");
            assert_eq!(
                body(&result)["error"]["kind"],
                kind,
                "{sheet} -> {new_file}"
            );
            assert_eq!(snapshot(dir), before, "{sheet} -> {new_file}");
        }
    }

    #[tokio::test]
    async fn a_board_open_in_kicad_is_reported_and_nothing_is_written() {
        let tmp = project();
        let dir = tmp.path();
        let before = snapshot(dir);
        let server = spawn_kicad_holding_board(&dir.join("demo.kicad_pcb"), |_| None);
        let ctx = ctx_talking_to(server.address().to_string());
        let (sheet, new_file) = ("strip.kicad_sch", "sheets/strip.kicad_sch");

        let planned = body(&call(dir, &ctx, sheet, new_file, true).await.unwrap());
        assert!(
            planned["blocked_by"]
                .as_str()
                .unwrap()
                .contains("holds this board open"),
            "{planned}"
        );
        assert_eq!(planned["board"]["footprints_updated"], 2);
        let refused = call(dir, &ctx, sheet, new_file, false).await.unwrap();
        assert!(refused.is_error);
        assert_eq!(snapshot(dir), before);
    }

    /// KiCad locks the root sheet it opened, not the children.
    #[tokio::test]
    async fn a_schematic_open_in_kicad_refuses_a_move_that_does_not_touch_it() {
        let tmp = project();
        let dir = tmp.path();
        std::fs::write(dir.join("~demo.kicad_sch.lck"), "user\nhost\n").unwrap();
        let before = snapshot(dir);
        let ctx = ctx_talking_to(String::new());
        call(
            dir,
            &ctx,
            "sub/deep/leaf.kicad_sch",
            "leaf.kicad_sch",
            false,
        )
        .await
        .expect_err("dispatch classifies the lock");
        assert_eq!(snapshot(dir), before);
    }

    /// A save landing between the move and the rewrite is kept, and the move
    /// is undone, new folders included.
    #[tokio::test]
    async fn a_parent_saved_meanwhile_undoes_the_move() {
        let tmp = project();
        let dir = tmp.path().to_path_buf();
        let root = dir.join("demo.kicad_sch");
        let mut expected = snapshot(&dir);
        let saved = format!("{}\n", read(&root));
        expected.insert("demo.kicad_sch".to_owned(), Some(saved.clone()));
        rewrite_hook::set(move || std::fs::write(&root, saved).unwrap());
        let ctx = ctx_talking_to(String::new());
        let result = call(&dir, &ctx, "strip.kicad_sch", "a/b/strip.kicad_sch", false)
            .await
            .unwrap();
        assert!(!rewrite_hook::armed());
        assert_eq!(body(&result)["error"]["kind"], "conflict");
        assert_eq!(snapshot(&dir), expected);
    }

    /// The board and root are rewritten before the nested parent, whose folder
    /// refuses the write.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_write_failing_part_way_undoes_everything() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = project();
        let dir = tmp.path();
        // Place the shared sheet from the nested parent as well.
        let mid = dir.join("sub/mid.kicad_sch");
        std::fs::write(
            &mid,
            read(&mid).replace("deep/leaf.kicad_sch", "../strip.kicad_sch"),
        )
        .unwrap();
        let before = snapshot(dir);
        let sealed = dir.join("sub");
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o555)).unwrap();
        if std::fs::write(sealed.join("probe"), "").is_ok() {
            return; // Permissions are not enforced (running as root).
        }
        let ctx = ctx_talking_to(String::new());
        let result = call(dir, &ctx, "strip.kicad_sch", "a/strip.kicad_sch", false).await;
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err(), "{result:?}");
        assert_eq!(snapshot(dir), before);
    }

    #[tokio::test]
    async fn a_sheet_of_no_project_is_refused() {
        let tmp = project();
        let dir = tmp.path();
        std::fs::remove_file(dir.join("demo.kicad_pro")).unwrap();
        let ctx = ctx_talking_to(String::new());
        let result = call(dir, &ctx, "strip.kicad_sch", "a.kicad_sch", false)
            .await
            .unwrap();
        assert_eq!(body(&result)["error"]["kind"], "invalid_argument");
        assert!(dir.join("strip.kicad_sch").exists());
    }

    /// Two projects placing one sheet: the other's references would break.
    #[tokio::test]
    async fn a_sheet_two_projects_place_is_refused() {
        let tmp = project();
        let dir = tmp.path();
        copy_to(&dir.join("nested"));
        let root = dir.join("demo.kicad_sch");
        std::fs::write(
            &root,
            read(&root).replace("\"strip.kicad_sch", "\"nested/strip.kicad_sch"),
        )
        .unwrap();
        let before = snapshot(dir);
        let ctx = ctx_talking_to(String::new());
        let result = call(dir, &ctx, "nested/strip.kicad_sch", "a.kicad_sch", false)
            .await
            .unwrap();
        assert_eq!(body(&result)["error"]["kind"], "conflict");
        assert_eq!(snapshot(dir), before);
    }
}

/// Sheet add, delete and duplicate keep each symbol's instance paths to the
/// sheets that place it (#478). The fixture and its KiCad netlist oracle are
/// described in `tests/fixtures/sheet_instance_paths/README.md`.
#[cfg(test)]
mod instance_path_lifecycle_tests {
    use crate::tools::{sheet_instance_context, validate_sheet_instance_state, ServerConfig};
    use konnect_schematic_editor as cse;
    use konnect_sexp::{parse_sexp, SexpNode};
    use serde_json::{json, Value};
    use std::path::{Path, PathBuf};
    use tempfile::TempDir;

    // Identities from the fixture, as KiCad 10.0.6's netlist reports them.
    const ROOT: &str = "d0dc0cde-fd00-4536-b512-b225e546d529";
    const SHARED_B: &str = "960dfe25-e6b4-4474-bf97-e779fae4b5e1";
    const MID: &str = "5c0eb261-ed77-46f8-b89a-8b0c68833e04";
    /// Sheets the fixture deleted; paths naming them are stale.
    const DELETED_CHILD: &str = "8cfbc41c-1769-4f0e-a76a-3a88df1bb62b";
    const DELETED_LEAF: &str = "824b7475-7b88-4c1b-8c63-e9c488733098";

    fn project() -> (TempDir, PathBuf) {
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sheet_instance_paths");
        let tmp = TempDir::new().unwrap();
        for entry in std::fs::read_dir(&source).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            if name.to_string_lossy().ends_with(".md") {
                continue;
            }
            std::fs::copy(entry.path(), tmp.path().join(name)).unwrap();
        }
        let root = tmp.path().join("demo.kicad_sch");
        (tmp, root)
    }

    async fn served(tool: &str, arguments: Value) -> (bool, Value) {
        let handler = crate::mcp::handler::McpHandler::new(ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: true,
            eager_toolsets: false,
        })
        .await
        .unwrap();
        let result = handler
            .handle_message(json!({"jsonrpc": "2.0", "id": 478, "method": "tools/call",
                "params": {"name": tool, "arguments": arguments}}))
            .await
            .unwrap()
            .result
            .unwrap();
        let text = result["content"][0]["text"].as_str().unwrap();
        let body = serde_json::from_str(text).unwrap_or_else(|_| json!(text));
        (result["isError"] == json!(true), body)
    }

    /// Every `(project, path)` each placed symbol records, sorted, by
    /// reference. Read from the raw file rather than the editor model the
    /// code under test uses.
    fn recorded(file: &Path) -> Vec<(String, Vec<(String, String)>)> {
        let tree = parse_sexp(&std::fs::read_to_string(file).unwrap()).unwrap();
        tree.find_all("symbol")
            .into_iter()
            .filter(|symbol| symbol.find("lib_id").is_some())
            .map(|symbol| {
                let reference = symbol
                    .find_all("property")
                    .into_iter()
                    .find(|property| {
                        property.get(1).and_then(SexpNode::as_str) == Some("Reference")
                    })
                    .and_then(|property| property.get(2).and_then(SexpNode::as_str))
                    .unwrap()
                    .to_owned();
                let mut paths = Vec::new();
                for project in symbol.find("instances").unwrap().find_all("project") {
                    let name = project.get(1).and_then(SexpNode::as_str).unwrap();
                    for path in project.find_all("path") {
                        let path = path.get(1).and_then(SexpNode::as_str).unwrap();
                        paths.push((name.to_owned(), path.to_owned()));
                    }
                }
                paths.sort();
                (reference, paths)
            })
            .collect()
    }

    fn demo(paths: &[String]) -> Vec<(String, String)> {
        let mut paths: Vec<_> = paths
            .iter()
            .map(|path| ("demo".to_owned(), path.clone()))
            .collect();
        paths.sort();
        paths
    }

    fn sheet_uuid(file: &Path, name: &str) -> String {
        cse::Schematic::load(file)
            .unwrap()
            .sheets
            .by_name(name)
            .unwrap()
            .uuid
            .clone()
    }

    /// The precondition every later Konnect write to `file` checks.
    fn writable(file: &Path) -> Result<(), String> {
        let mut schematic = cse::Schematic::load(file).unwrap();
        let context = sheet_instance_context(file, &mut schematic).map_err(|e| e.to_string())?;
        validate_sheet_instance_state(file, &schematic, &context).map_err(|e| e.to_string())
    }

    #[test]
    fn the_fixture_starts_stale_where_the_readme_says() {
        let (tmp, _root) = project();
        let child = tmp.path().join("child.kicad_sch");
        let paths = &recorded(&child)[0].1;
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().any(|(_, path)| path.ends_with(DELETED_CHILD)));
        assert!(writable(&child).unwrap_err().contains("stale"));
        assert!(writable(&tmp.path().join("shared.kicad_sch")).is_ok());
    }

    /// The readback a relink ends with, run against the file #478 wrote.
    #[test]
    fn readback_flags_a_child_the_hierarchy_does_not_place_as_recorded() {
        let (tmp, _root) = project();
        let child = tmp.path().join("child.kicad_sch");
        let live = format!("/{ROOT}/a92b6a1a-7166-40e6-b18f-7a9e05809f8e");
        let stale = format!("/{ROOT}/{DELETED_CHILD}");
        let verify = |link: super::ChildLink| {
            link.verify(&child, "demo", "add_hierarchical_sheet")
                .map(|error| match &error.content[0] {
                    crate::mcp::protocol::ToolContent::Text { text } => text.clone(),
                    _ => panic!("expected text content"),
                })
        };

        // The file records exactly this set, but the hierarchy gives it only `live`.
        let error = verify(super::ChildLink::Exact(vec![live.clone(), stale])).unwrap();
        assert!(error.contains("mutation_outcome_uncertain"), "{error}");
        assert!(error.contains("hierarchy places the child"), "{error}");
        // The file does not record exactly the live set.
        let error = verify(super::ChildLink::Exact(vec![live.clone()])).unwrap();
        assert!(error.contains("do not record the expected"), "{error}");
        // An added path only has to be present.
        assert!(verify(super::ChildLink::Added(vec![live])).is_none());
    }

    #[tokio::test]
    async fn re_adding_a_sheet_keys_its_symbols_to_the_new_sheet_only() {
        let (tmp, root) = project();
        let child = tmp.path().join("child.kicad_sch");
        let schematic = root.display().to_string();

        let (failed, _) = served(
            "delete_sheet",
            json!({"schematic": schematic, "sheet_name": "Child"}),
        )
        .await;
        assert!(!failed);
        let (failed, body) = served(
            "add_hierarchical_sheet",
            json!({"schematic": schematic, "sheet_file": "child.kicad_sch", "sheet_name": "Child"}),
        )
        .await;
        assert!(!failed, "{body}");

        let live = format!("/{ROOT}/{}", sheet_uuid(&root, "Child"));
        assert_eq!(recorded(&child), vec![("R1".to_owned(), demo(&[live]))]);
        assert_eq!(body["patched_symbol_instances"], json!(1));
        writable(&child).unwrap();
    }

    #[tokio::test]
    async fn linking_a_file_drops_the_path_of_its_deleted_sheet() {
        let (tmp, root) = project();
        let leaf = tmp.path().join("leaf.kicad_sch");

        let (failed, body) = served(
            "add_hierarchical_sheet",
            json!({"schematic": root.display().to_string(), "sheet_file": "leaf.kicad_sch",
                   "sheet_name": "Leaf"}),
        )
        .await;
        assert!(!failed, "{body}");

        let live = format!("/{ROOT}/{}", sheet_uuid(&root, "Leaf"));
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&[live]))]);
        assert!(!std::fs::read_to_string(&leaf)
            .unwrap()
            .contains(DELETED_LEAF));
        writable(&leaf).unwrap();
    }

    #[tokio::test]
    async fn a_second_placement_keeps_the_first() {
        let (tmp, root) = project();
        let leaf = tmp.path().join("leaf.kicad_sch");
        let schematic = root.display().to_string();
        for name in ["Leaf A", "Leaf B"] {
            let (failed, body) = served(
                "add_hierarchical_sheet",
                json!({"schematic": schematic, "sheet_file": "leaf.kicad_sch", "sheet_name": name}),
            )
            .await;
            assert!(!failed, "{body}");
        }

        let live = [
            format!("/{ROOT}/{}", sheet_uuid(&root, "Leaf A")),
            format!("/{ROOT}/{}", sheet_uuid(&root, "Leaf B")),
        ];
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&live))]);
        writable(&leaf).unwrap();
    }

    #[tokio::test]
    async fn deleting_one_placement_of_a_shared_file_unlinks_only_that_one() {
        let (tmp, root) = project();
        let shared = tmp.path().join("shared.kicad_sch");

        let (failed, body) = served(
            "delete_sheet",
            json!({"schematic": root.display().to_string(), "sheet_name": "Shared A"}),
        )
        .await;
        assert!(!failed, "{body}");

        let live = format!("/{ROOT}/{SHARED_B}");
        assert_eq!(recorded(&shared), vec![("R2".to_owned(), demo(&[live]))]);
        assert_eq!(body["unlinked_symbol_instances"], json!(1));
        writable(&shared).unwrap();
    }

    #[tokio::test]
    async fn deleting_the_only_placement_leaves_the_file_untouched() {
        let (tmp, root) = project();
        let child = tmp.path().join("child.kicad_sch");
        let before = std::fs::read(&child).unwrap();

        let (failed, body) = served(
            "delete_sheet",
            json!({"schematic": root.display().to_string(), "sheet_name": "Child"}),
        )
        .await;
        assert!(!failed, "{body}");

        assert_eq!(std::fs::read(&child).unwrap(), before);
        assert_eq!(body["unlinked_symbol_instances"], json!(0));
    }

    #[tokio::test]
    async fn a_nested_sheet_is_keyed_from_the_root_through_its_parent() {
        let (tmp, _root) = project();
        let mid = tmp.path().join("mid.kicad_sch");
        let leaf = tmp.path().join("leaf.kicad_sch");

        let (failed, body) = served(
            "add_hierarchical_sheet",
            json!({"schematic": mid.display().to_string(), "sheet_file": "leaf.kicad_sch",
                   "sheet_name": "Leaf"}),
        )
        .await;
        assert!(!failed, "{body}");

        let nested = sheet_uuid(&mid, "Leaf");
        let live = format!("/{ROOT}/{MID}/{nested}");
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&[live]))]);
        // The sheet itself is keyed to its parent's place, in the project.
        let sheet = cse::Schematic::load(&mid).unwrap();
        let sheet = sheet.sheets.by_name("Leaf").unwrap();
        assert_eq!(sheet.page("demo"), body["sheet"]["page"].as_str());
        let mid_source = std::fs::read_to_string(&mid).unwrap();
        assert!(mid_source.contains(&format!("(path \"/{ROOT}/{MID}\"")));
        assert!(!mid_source.contains("(project \"mid\""));
        // Only the root carries the hierarchy's page-1 footer.
        assert!(!mid_source.contains("(sheet_instances"));
        writable(&leaf).unwrap();
    }

    #[tokio::test]
    async fn a_sheet_inside_a_reused_sheet_is_refused_before_writing() {
        let (tmp, _root) = project();
        let before: Vec<_> = ["demo", "shared", "leaf"]
            .iter()
            .map(|stem| std::fs::read(tmp.path().join(format!("{stem}.kicad_sch"))).unwrap())
            .collect();

        let (failed, body) = served(
            "add_hierarchical_sheet",
            json!({"schematic": tmp.path().join("shared.kicad_sch").display().to_string(),
                   "sheet_file": "leaf.kicad_sch", "sheet_name": "Leaf"}),
        )
        .await;

        assert!(failed);
        assert_eq!(body["error"]["kind"], json!("invalid_argument"), "{body}");
        assert!(body.to_string().contains("placed 2 times"), "{body}");
        for (stem, bytes) in ["demo", "shared", "leaf"].iter().zip(before) {
            assert_eq!(
                std::fs::read(tmp.path().join(format!("{stem}.kicad_sch"))).unwrap(),
                bytes
            );
        }
    }

    #[tokio::test]
    async fn a_project_root_without_a_uuid_still_takes_a_sheet() {
        let (tmp, root) = project();
        let source = std::fs::read_to_string(&root).unwrap();
        let line = format!("\t(uuid \"{ROOT}\")\n");
        assert!(source.contains(&line));
        std::fs::write(&root, source.replacen(&line, "", 1)).unwrap();

        let (failed, body) = served(
            "add_hierarchical_sheet",
            json!({"schematic": root.display().to_string(), "sheet_file": "leaf.kicad_sch",
                   "sheet_name": "Leaf"}),
        )
        .await;
        assert!(!failed, "{body}");

        let added = cse::Schematic::load(&root).unwrap().uuid.unwrap();
        let live = format!("/{added}/{}", sheet_uuid(&root, "Leaf"));
        let leaf = tmp.path().join("leaf.kicad_sch");
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&[live]))]);
    }

    #[tokio::test]
    async fn a_child_that_cannot_be_unlinked_does_not_block_the_delete() {
        let (tmp, root) = project();
        let shared = tmp.path().join("shared.kicad_sch");
        // A placed symbol without a UUID cannot be patched as an item.
        let source = std::fs::read_to_string(&shared).unwrap();
        let line = "\t\t(uuid \"8c85d931-4026-450e-8014-055842798091\")\n";
        assert!(source.contains(line));
        std::fs::write(&shared, source.replacen(line, "", 1)).unwrap();
        let before = std::fs::read(&shared).unwrap();

        let (failed, body) = served(
            "delete_sheet",
            json!({"schematic": root.display().to_string(), "sheet_name": "Shared A"}),
        )
        .await;
        assert!(!failed, "{body}");

        assert!(cse::Schematic::load(&root)
            .unwrap()
            .sheets
            .by_name("Shared A")
            .is_none());
        assert_eq!(std::fs::read(&shared).unwrap(), before);
        assert_eq!(body["unlinked_symbol_instances"], json!(0));
    }

    #[tokio::test]
    async fn a_project_name_naming_another_project_is_refused_before_writing() {
        let (tmp, root) = project();
        let before: Vec<_> = ["demo", "leaf"]
            .iter()
            .map(|stem| std::fs::read(tmp.path().join(format!("{stem}.kicad_sch"))).unwrap())
            .collect();

        let (failed, body) = served(
            "add_hierarchical_sheet",
            json!({"schematic": root.display().to_string(), "sheet_file": "leaf.kicad_sch",
                   "sheet_name": "Leaf", "project_name": "other"}),
        )
        .await;

        assert!(failed);
        assert_eq!(body["error"]["kind"], json!("invalid_argument"), "{body}");
        assert_eq!(body["error"]["field"], json!("project_name"));
        for (stem, bytes) in ["demo", "leaf"].iter().zip(before) {
            assert_eq!(
                std::fs::read(tmp.path().join(format!("{stem}.kicad_sch"))).unwrap(),
                bytes
            );
        }
    }

    #[tokio::test]
    async fn an_unreadable_sheet_keeps_paths_that_cannot_be_proven_stale() {
        let (tmp, root) = project();
        std::fs::remove_file(tmp.path().join("mid.kicad_sch")).unwrap();
        let leaf = tmp.path().join("leaf.kicad_sch");

        let (failed, body) = served(
            "add_hierarchical_sheet",
            json!({"schematic": root.display().to_string(), "sheet_file": "leaf.kicad_sch",
                   "sheet_name": "Leaf"}),
        )
        .await;
        assert!(!failed, "{body}");

        let kept = [
            format!("/{ROOT}/{DELETED_LEAF}"),
            format!("/{ROOT}/{}", sheet_uuid(&root, "Leaf")),
        ];
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&kept))]);
    }

    #[tokio::test]
    async fn a_duplicate_is_keyed_to_its_own_sheet_only() {
        let (tmp, root) = project();

        let (failed, body) = served(
            "duplicate_sheet",
            json!({"schematic": root.display().to_string(), "source_sheet_name": "Child",
                   "new_sheet_name": "Copy", "new_file": "copy.kicad_sch"}),
        )
        .await;
        assert!(!failed, "{body}");

        let copy = tmp.path().join("copy.kicad_sch");
        let live = format!("/{ROOT}/{}", sheet_uuid(&root, "Copy"));
        assert_eq!(recorded(&copy), vec![("R1".to_owned(), demo(&[live]))]);
        writable(&copy).unwrap();
    }

    async fn done(tool: &str, arguments: Value) -> Value {
        let (failed, body) = served(tool, arguments).await;
        assert!(!failed, "{tool}: {body}");
        body
    }

    /// Leaf placed in Mid, as the fixture's README describes.
    async fn with_leaf_in_mid() -> (TempDir, PathBuf, PathBuf) {
        let (tmp, root) = project();
        let mid = tmp.path().join("mid.kicad_sch");
        done(
            "add_hierarchical_sheet",
            json!({"schematic": mid, "sheet_file": "leaf.kicad_sch", "sheet_name": "Leaf"}),
        )
        .await;
        (tmp, root, mid)
    }

    #[tokio::test]
    async fn a_duplicate_inside_a_child_sheet_is_keyed_from_the_root() {
        let (tmp, _root, mid) = with_leaf_in_mid().await;
        done(
            "duplicate_sheet",
            json!({"schematic": mid, "source_sheet_name": "Leaf",
                   "new_sheet_name": "Copy", "new_file": "copy.kicad_sch"}),
        )
        .await;
        let copy = tmp.path().join("copy.kicad_sch");
        let live = format!("/{ROOT}/{MID}/{}", sheet_uuid(&mid, "Copy"));
        assert_eq!(recorded(&copy), vec![("R3".to_owned(), demo(&[live]))]);
        writable(&copy).unwrap();
    }

    /// Placing a file again also places every sheet nested in it again.
    #[tokio::test]
    async fn placing_a_file_with_a_nested_sheet_keys_the_nested_symbols_too() {
        let (tmp, root, mid) = with_leaf_in_mid().await;
        let leaf = tmp.path().join("leaf.kicad_sch");
        let nested = sheet_uuid(&mid, "Leaf");
        let first = format!("/{ROOT}/{MID}/{nested}");

        let body = done(
            "add_hierarchical_sheet",
            json!({"schematic": root, "sheet_file": "mid.kicad_sch", "sheet_name": "Mid 2"}),
        )
        .await;
        let second = format!("/{ROOT}/{}/{nested}", sheet_uuid(&root, "Mid 2"));
        assert_eq!(
            recorded(&leaf),
            vec![("R3".to_owned(), demo(&[first.clone(), second]))]
        );
        assert_eq!(body["patched_symbol_instances"], json!(1));
        writable(&leaf).unwrap();

        let body = done(
            "delete_sheet",
            json!({"schematic": root, "sheet_name": "Mid 2"}),
        )
        .await;
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&[first]))]);
        assert_eq!(body["unlinked_symbol_instances"], json!(1));
        writable(&leaf).unwrap();
    }

    /// The copy's own sheet symbols get new UUIDs, so the file they share with
    /// the source is reached by a path no one has seen before.
    #[tokio::test]
    async fn duplicating_a_file_with_a_nested_sheet_keys_the_nested_symbols_too() {
        let (tmp, root, mid) = with_leaf_in_mid().await;
        let leaf = tmp.path().join("leaf.kicad_sch");
        done(
            "duplicate_sheet",
            json!({"schematic": root, "source_sheet_name": "Mid",
                   "new_sheet_name": "Mid 2", "new_file": "mid2.kicad_sch"}),
        )
        .await;
        let copy = tmp.path().join("mid2.kicad_sch");
        let live = [
            format!("/{ROOT}/{MID}/{}", sheet_uuid(&mid, "Leaf")),
            format!(
                "/{ROOT}/{}/{}",
                sheet_uuid(&root, "Mid 2"),
                sheet_uuid(&copy, "Leaf")
            ),
        ];
        assert_ne!(sheet_uuid(&mid, "Leaf"), sheet_uuid(&copy, "Leaf"));
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&live))]);
        writable(&leaf).unwrap();
    }

    /// A nested parent whose child lies above it: the edit spans two folders.
    #[tokio::test]
    async fn a_shared_sheet_outside_the_parents_folder_can_still_be_unlinked() {
        let (tmp, root) = project();
        let folder = tmp.path().join("sub");
        std::fs::create_dir(&folder).unwrap();
        let mid = folder.join("mid.kicad_sch");
        std::fs::rename(tmp.path().join("mid.kicad_sch"), &mid).unwrap();
        let source = std::fs::read_to_string(&root).unwrap();
        std::fs::write(
            &root,
            source.replace("\"mid.kicad_sch\"", "\"sub/mid.kicad_sch\""),
        )
        .unwrap();
        std::fs::rename(
            tmp.path().join("leaf.kicad_sch"),
            folder.join("leaf.kicad_sch"),
        )
        .unwrap();
        done(
            "add_hierarchical_sheet",
            json!({"schematic": mid, "sheet_file": "leaf.kicad_sch", "sheet_name": "Leaf"}),
        )
        .await;
        // Point the nested sheet at the file the root also places.
        let nested = std::fs::read_to_string(&mid).unwrap();
        std::fs::write(
            &mid,
            nested.replace("\"leaf.kicad_sch\"", "\"../shared.kicad_sch\""),
        )
        .unwrap();
        let shared = tmp.path().join("shared.kicad_sch");
        let before = recorded(&shared);
        let source = std::fs::read_to_string(&shared).unwrap();
        let instance = format!("(path \"/{ROOT}/{SHARED_B}\"");
        let nested_path = format!("/{ROOT}/{MID}/{}", sheet_uuid(&mid, "Leaf"));
        assert!(source.contains(&instance));
        std::fs::write(
            &shared,
            source.replace(
                &instance,
                &format!(
                    "(path \"{nested_path}\"\n\t\t\t\t\t(reference \"R2\")\n\t\t\t\t\t(unit 1)\n\t\t\t\t)\n\t\t\t\t{instance}"
                ),
            ),
        )
        .unwrap();
        writable(&shared).unwrap();

        done(
            "delete_sheet",
            json!({"schematic": mid, "sheet_name": "Leaf"}),
        )
        .await;
        assert_eq!(recorded(&shared), before);
        writable(&shared).unwrap();
    }

    const OTHER: &str = "0e0e0e0e-fd00-4536-b512-b225e546d529";

    /// The project with a second root sheet, listed the way KiCad 10 lists
    /// one, that places `file` as "Theirs". Returns that root and the path it
    /// gives the file.
    async fn with_second_root_placing(folder: &Path, file: &str) -> (PathBuf, String) {
        let other = folder.join("other.kicad_sch");
        let blank = konnect_sexp::schematic::format_blank_schematic();
        let own = cse::Schematic::from_source(&other, blank.clone())
            .unwrap()
            .uuid
            .unwrap();
        std::fs::write(&other, blank.replace(&own, OTHER)).unwrap();
        let project = folder.join("demo.kicad_pro");
        let mut settings: Value =
            serde_json::from_str(&std::fs::read_to_string(&project).unwrap()).unwrap();
        settings["schematic"]["top_level_sheets"] = json!([
            {"filename": "demo.kicad_sch", "name": "demo", "uuid": ROOT},
            {"filename": "other.kicad_sch", "name": "other", "uuid": OTHER},
        ]);
        std::fs::write(&project, settings.to_string()).unwrap();
        done(
            "add_hierarchical_sheet",
            json!({"schematic": other, "sheet_file": file, "sheet_name": "Theirs"}),
        )
        .await;
        let path = format!("/{OTHER}/{}", sheet_uuid(&other, "Theirs"));
        (other, path)
    }

    #[tokio::test]
    async fn adding_and_deleting_keep_a_shared_files_paths_under_another_root() {
        let (tmp, root) = project();
        let shared = tmp.path().join("shared.kicad_sch");
        let mut live: Vec<String> = recorded(&shared)[0]
            .1
            .iter()
            .map(|(_, path)| path.clone())
            .collect();
        assert_eq!(live.len(), 2);

        // Added under the second root: the first root's paths stay.
        let (other, theirs) = with_second_root_placing(tmp.path(), "shared.kicad_sch").await;
        live.push(theirs.clone());
        assert_eq!(recorded(&shared), vec![("R2".to_owned(), demo(&live))]);
        writable(&shared).unwrap();

        // Added and deleted under the first root: the second root's stays.
        done(
            "add_hierarchical_sheet",
            json!({"schematic": root, "sheet_file": "shared.kicad_sch", "sheet_name": "Third"}),
        )
        .await;
        let mut with_third = live.clone();
        with_third.push(format!("/{ROOT}/{}", sheet_uuid(&root, "Third")));
        assert_eq!(
            recorded(&shared),
            vec![("R2".to_owned(), demo(&with_third))]
        );
        done(
            "delete_sheet",
            json!({"schematic": root, "sheet_name": "Third"}),
        )
        .await;
        assert_eq!(recorded(&shared), vec![("R2".to_owned(), demo(&live))]);
        for name in ["Shared A", "Shared B"] {
            done(
                "delete_sheet",
                json!({"schematic": root, "sheet_name": name}),
            )
            .await;
        }
        assert_eq!(recorded(&shared), vec![("R2".to_owned(), demo(&[theirs]))]);
        writable(&shared).unwrap();

        // Deleted under the second root: nothing places it any more.
        done(
            "delete_sheet",
            json!({"schematic": other, "sheet_name": "Theirs"}),
        )
        .await;
    }

    #[tokio::test]
    async fn deleting_under_the_second_root_keeps_the_first_roots_paths() {
        let (tmp, _root) = project();
        let shared = tmp.path().join("shared.kicad_sch");
        let before = recorded(&shared);
        let (other, _) = with_second_root_placing(tmp.path(), "shared.kicad_sch").await;
        done(
            "delete_sheet",
            json!({"schematic": other, "sheet_name": "Theirs"}),
        )
        .await;
        assert_eq!(recorded(&shared), before);
        writable(&shared).unwrap();
    }

    /// Duplicating Mid places Leaf again; the second root places it too.
    #[tokio::test]
    async fn duplicating_keeps_a_nested_files_paths_under_another_root() {
        let (tmp, root, mid) = with_leaf_in_mid().await;
        let leaf = tmp.path().join("leaf.kicad_sch");
        let (_, theirs) = with_second_root_placing(tmp.path(), "leaf.kicad_sch").await;
        done(
            "duplicate_sheet",
            json!({"schematic": root, "source_sheet_name": "Mid",
                   "new_sheet_name": "Mid 2", "new_file": "mid2.kicad_sch"}),
        )
        .await;
        let copy = tmp.path().join("mid2.kicad_sch");
        let live = [
            theirs,
            format!("/{ROOT}/{MID}/{}", sheet_uuid(&mid, "Leaf")),
            format!(
                "/{ROOT}/{}/{}",
                sheet_uuid(&root, "Mid 2"),
                sheet_uuid(&copy, "Leaf")
            ),
        ];
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&live))]);
        writable(&leaf).unwrap();
    }

    /// Either root sheet can itself be placed as a sheet, and then keeps the
    /// path its symbols have as a root.
    #[tokio::test]
    async fn placing_a_root_sheet_under_another_root_keeps_its_own_path() {
        let (tmp, root) = project();
        let (other, _) = with_second_root_placing(tmp.path(), "shared.kicad_sch").await;
        let source = std::fs::read_to_string(tmp.path().join("leaf.kicad_sch")).unwrap();
        let own = cse::Schematic::load(tmp.path().join("leaf.kicad_sch"))
            .unwrap()
            .uuid
            .unwrap();
        std::fs::write(
            &other,
            source
                .replace(&own, OTHER)
                .replace(&format!("/{ROOT}/{DELETED_LEAF}"), &format!("/{OTHER}")),
        )
        .unwrap();
        writable(&other).unwrap();
        done(
            "add_hierarchical_sheet",
            json!({"schematic": root, "sheet_file": "other.kicad_sch", "sheet_name": "Other"}),
        )
        .await;
        let live = [
            format!("/{OTHER}"),
            format!("/{ROOT}/{}", sheet_uuid(&root, "Other")),
        ];
        assert_eq!(recorded(&other), vec![("R3".to_owned(), demo(&live))]);
    }

    /// `(sheet name, path, page)` of every page entry a file's sheet symbols
    /// hold under `demo`, sorted.
    fn pages(file: &Path) -> Vec<(String, String, String)> {
        let schematic = cse::Schematic::load(file).unwrap();
        let mut found: Vec<_> = schematic
            .sheets
            .iter()
            .flat_map(|sheet| {
                sheet
                    .instances
                    .iter()
                    .filter(|instance| instance.project_name == "demo")
                    .map(|instance| {
                        (
                            sheet.name().to_owned(),
                            instance.path.clone(),
                            instance.page.clone(),
                        )
                    })
            })
            .collect();
        found.sort();
        found
    }

    /// Mid's page entries, without the numbers, for the paths Mid has.
    fn page_paths(file: &Path) -> Vec<String> {
        pages(file).into_iter().map(|(_, path, _)| path).collect()
    }

    #[tokio::test]
    async fn placing_a_file_again_gives_its_nested_sheet_a_page_there() {
        let (_tmp, root, mid) = with_leaf_in_mid().await;
        let first = pages(&mid);
        assert_eq!(first.len(), 1);
        done(
            "add_hierarchical_sheet",
            json!({"schematic": root, "sheet_file": "mid.kicad_sch", "sheet_name": "Mid 2"}),
        )
        .await;
        let after = pages(&mid);
        let second = format!("/{ROOT}/{}", sheet_uuid(&root, "Mid 2"));
        assert_eq!(after.len(), 2, "{after:?}");
        assert!(after.contains(&first[0]), "the first page stays: {after:?}");
        let added = after.iter().find(|entry| entry.1 == second).unwrap();
        // The new page is one no other sheet of the project has.
        let taken: Vec<String> = pages(&root)
            .into_iter()
            .chain(first.clone())
            .map(|(_, _, page)| page)
            .collect();
        assert!(!taken.contains(&added.2), "{} in {taken:?}", added.2);

        done(
            "delete_sheet",
            json!({"schematic": root, "sheet_name": "Mid 2"}),
        )
        .await;
        assert_eq!(pages(&mid), first);
    }

    #[tokio::test]
    async fn a_duplicate_gives_its_nested_sheet_a_page_under_the_copy() {
        let (tmp, root, mid) = with_leaf_in_mid().await;
        let first = pages(&mid);
        done(
            "duplicate_sheet",
            json!({"schematic": root, "source_sheet_name": "Mid",
                   "new_sheet_name": "Mid 2", "new_file": "mid2.kicad_sch"}),
        )
        .await;
        let copy = tmp.path().join("mid2.kicad_sch");
        assert_eq!(
            page_paths(&copy),
            [format!("/{ROOT}/{}", sheet_uuid(&root, "Mid 2"))]
        );
        assert_ne!(pages(&copy)[0].2, first[0].2);
        assert_eq!(pages(&mid), first);
    }

    #[tokio::test]
    async fn repointing_a_sheet_moves_the_instance_paths_to_the_new_file() {
        let (tmp, root) = project();
        let (shared, leaf) = (
            tmp.path().join("shared.kicad_sch"),
            tmp.path().join("leaf.kicad_sch"),
        );
        let b = format!("/{ROOT}/{SHARED_B}");
        let a = format!("/{ROOT}/{}", sheet_uuid(&root, "Shared A"));
        let body = done(
            "edit_sheet",
            json!({"schematic": root, "sheet_name": "Shared B", "new_file": "leaf.kicad_sch"}),
        )
        .await;
        assert_eq!(recorded(&leaf), vec![("R3".to_owned(), demo(&[b]))]);
        assert_eq!(recorded(&shared), vec![("R2".to_owned(), demo(&[a]))]);
        assert_eq!(body["patched_symbol_instances"], json!(2));
        writable(&leaf).unwrap();
        writable(&shared).unwrap();
    }

    /// Repointed inside a child sheet, at a file with a sheet of its own.
    #[tokio::test]
    async fn repointing_a_nested_sheet_keys_everything_below_it() {
        let (tmp, root, mid) = with_leaf_in_mid().await;
        let leaf = tmp.path().join("leaf.kicad_sch");
        let outer = tmp.path().join("outer.kicad_sch");
        std::fs::write(&outer, konnect_sexp::schematic::format_blank_schematic()).unwrap();
        done(
            "add_hierarchical_sheet",
            json!({"schematic": root, "sheet_file": "outer.kicad_sch", "sheet_name": "Outer"}),
        )
        .await;
        done(
            "add_hierarchical_sheet",
            json!({"schematic": outer, "sheet_file": "child.kicad_sch", "sheet_name": "In"}),
        )
        .await;
        let nested_mid = format!(
            "/{ROOT}/{}/{}",
            sheet_uuid(&root, "Outer"),
            sheet_uuid(&outer, "In")
        );
        done(
            "edit_sheet",
            json!({"schematic": outer, "sheet_name": "In", "new_file": "mid.kicad_sch"}),
        )
        .await;
        let inner = sheet_uuid(&mid, "Leaf");
        assert_eq!(
            recorded(&leaf),
            vec![(
                "R3".to_owned(),
                demo(&[
                    format!("/{ROOT}/{MID}/{inner}"),
                    format!("{nested_mid}/{inner}")
                ])
            )]
        );
        let mut placed = vec![format!("/{ROOT}/{MID}"), nested_mid];
        placed.sort();
        assert_eq!(page_paths(&mid), placed);
        writable(&leaf).unwrap();
        writable(&tmp.path().join("child.kicad_sch")).unwrap();
    }

    /// A broken sheet elsewhere hides the parent's place in the project. The
    /// repair itself must still be possible, and say what it left out.
    #[tokio::test]
    async fn repointing_works_without_a_provable_place_and_says_so() {
        let (tmp, _root, mid) = with_leaf_in_mid().await;
        std::fs::remove_file(tmp.path().join("child.kicad_sch")).unwrap();
        let body = done(
            "edit_sheet",
            json!({"schematic": mid, "sheet_name": "Leaf", "new_file": "shared.kicad_sch"}),
        )
        .await;
        assert_eq!(body["changed_fields"], json!(["file"]));
        assert!(body["instances_not_updated"].is_string(), "{body}");
    }

    #[tokio::test]
    async fn the_default_project_name_inside_a_child_sheet_is_the_owners() {
        let (_tmp, _root, mid) = with_leaf_in_mid().await;
        let page = pages(&mid)[0].2.clone();
        let body = done(
            "edit_sheet",
            json!({"schematic": mid, "sheet_name": "Leaf", "x": 30.0, "y": 30.0}),
        )
        .await;
        assert_eq!(body["sheet"]["page"], json!(page));
        let body = done("get_sheet_hierarchy", json!({"schematic": mid})).await;
        assert_eq!(body["children"][0]["page"], json!(page), "{body}");
    }

    /// Pages are numbered from the root; from a child sheet they would be
    /// keyed to a hierarchy KiCad does not have.
    #[tokio::test]
    async fn renumbering_from_a_child_sheet_is_refused_before_writing() {
        let (_tmp, _root, mid) = with_leaf_in_mid().await;
        let before = std::fs::read_to_string(&mid).unwrap();
        let (failed, body) = served("renumber_sheet_pages", json!({"schematic": mid})).await;
        assert_eq!(std::fs::read_to_string(&mid).unwrap(), before);
        assert!(failed, "{body}");
        assert_eq!(body["error"]["field"], json!("schematic"));
    }

    #[tokio::test]
    async fn an_unreadable_file_is_not_silently_left_unkeyed() {
        let (tmp, root) = project();
        let broken = tmp.path().join("broken.kicad_sch");
        std::fs::write(&broken, "(kicad_sch").unwrap();
        let before = std::fs::read_to_string(&root).unwrap();
        let (failed, _) = served(
            "add_hierarchical_sheet",
            json!({"schematic": root, "sheet_file": "broken.kicad_sch", "sheet_name": "Broken"}),
        )
        .await;
        assert!(failed);
        assert_eq!(std::fs::read_to_string(&root).unwrap(), before);
        let body = done(
            "edit_sheet",
            json!({"schematic": root, "sheet_name": "Mid", "new_file": "broken.kicad_sch"}),
        )
        .await;
        assert!(body["instances_not_updated"].is_string(), "{body}");
    }
}
