//! Live, revision-aware edits to 3D models on placed footprints (#305).

use crate::mcp::error::ToolErrorKind;
use crate::mcp::protocol::CallToolResult;
use crate::tool;
use crate::tools::{
    get_path, invalid_arg, ipc_target_error_result, opt_str, opt_str_list, require_str,
    with_bound_board_ipc_classified, BoardAccess, BoardBinding, ToolContext, ToolDef,
};
use anyhow::Error;
use konnect_ipc::client::FootprintTargetError;
use konnect_ipc::{
    IpcFootprint3DModel, IpcFootprint3DModelEdit, IpcFootprint3DModelEditOutcome,
    IpcFootprint3DModelPathEdit, IpcFootprint3DModelPathsOutcome, IpcFootprint3DModelSnapshot,
    IpcVector3,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) fn tool() -> ToolDef {
    tool!(
        "set_placed_footprint_models",
        "Inspect, append, replace, or remove one exact 3D-model entry on a placed footprint, or \
         change model paths on many footprints at once with mode replace_paths. \
         Requires the requested board open in KiCad and uses one native undo transaction; it \
         never rewrites an open board file. For one footprint, inspect first, then pass its exact \
         models_revision for every mutation. For replace_paths, the default dry run lists every \
         change; then pass dry_run false with its plan_revision. Results come from a fresh live \
         readback.",
        json!({
            "type": "object",
            "properties": {
                "board": { "type": "string" },
                "reference": { "type": "string", "description": "Exact reference designator, e.g. U1; required for every mode except replace_paths" },
                "mode": { "type": "string", "enum": ["inspect", "append", "replace", "remove", "replace_paths"] },
                "path_prefix": {
                    "type": "object",
                    "description": "replace_paths: replace this literal, case-sensitive start of a model path and keep the rest. End both with a slash to match a whole folder name",
                    "properties": {
                        "from": { "type": "string", "minLength": 1 },
                        "to": { "type": "string" }
                    },
                    "required": ["from", "to"]
                },
                "path_replacements": {
                    "type": "array",
                    "description": "replace_paths: exact old and new model paths, instead of path_prefix",
                    "minItems": 1,
                    "items": {
                        "type": "object",
                        "properties": {
                            "from": { "type": "string", "minLength": 1 },
                            "to": { "type": "string", "minLength": 1 }
                        },
                        "required": ["from", "to"]
                    }
                },
                "references": {
                    "type": "array",
                    "description": "replace_paths: change only footprints with these exact references; omit for every footprint on the board",
                    "minItems": 1,
                    "items": { "type": "string" }
                },
                "dry_run": { "type": "boolean", "default": true, "description": "replace_paths: list the changes without making them" },
                "expected_plan_revision": { "type": "string", "description": "replace_paths: exact plan_revision of the dry run; required when dry_run is false" },
                "model_index": { "type": "integer", "minimum": 0, "description": "Exact zero-based entry index; required for replace/remove" },
                "expected_models_revision": { "type": "string", "description": "Exact revision from inspect; required for append/replace/remove" },
                "model": {
                    "type": "object",
                    "description": "Complete replacement model; required for append/replace",
                    "properties": {
                        "path": { "type": "string" },
                        "offset_mm": { "$ref": "#/$defs/vector3Zero" },
                        "rotation_degrees": { "$ref": "#/$defs/vector3Zero" },
                        "scale": { "$ref": "#/$defs/vector3One" },
                        "visible": { "type": "boolean", "default": true },
                        "opacity": { "type": "number", "minimum": 0.0, "maximum": 1.0, "default": 1.0 }
                    },
                    "required": ["path"]
                }
            },
            "required": ["board", "mode"],
            "$defs": {
                "vector3Zero": {
                    "type": "object",
                    "properties": {
                        "x": { "type": "number", "default": 0.0 },
                        "y": { "type": "number", "default": 0.0 },
                        "z": { "type": "number", "default": 0.0 }
                    }
                },
                "vector3One": {
                    "type": "object",
                    "properties": {
                        "x": { "type": "number", "default": 1.0 },
                        "y": { "type": "number", "default": 1.0 },
                        "z": { "type": "number", "default": 1.0 }
                    }
                }
            }
        }),
        |args, ctx| async move { handle_set_placed_footprint_models(args, ctx).await }
    )
    .with_board_access(BoardAccess::LiveOnly)
}

enum LiveResult {
    Snapshot(Result<IpcFootprint3DModelSnapshot, Error>),
    Conflict(IpcFootprint3DModelSnapshot),
    Edited(Result<IpcFootprint3DModelEditOutcome, Error>),
}

async fn handle_set_placed_footprint_models(
    args: &Value,
    ctx: &ToolContext,
) -> anyhow::Result<CallToolResult> {
    let board = get_path(args, "board")?;
    if args["mode"] == "replace_paths" {
        return replace_paths(args, ctx, board).await;
    }
    for field in PATH_ARGUMENTS {
        if !args[field].is_null() {
            return Ok(invalid_arg(field, "is only used by mode replace_paths"));
        }
    }
    let reference = match require_str(args, "reference") {
        Ok(value) => value.to_string(),
        Err(result) => return Ok(result),
    };
    if reference.trim().is_empty() {
        return Ok(invalid_arg("reference", "must not be empty"));
    }
    let mode = match require_str(args, "mode") {
        Ok(value) => value,
        Err(result) => return Ok(result),
    };
    let edit = match parse_edit(args, mode) {
        Ok(edit) => edit,
        Err(result) => return Ok(result),
    };
    let expected_revision = if edit.is_some() {
        match args.get("expected_models_revision").and_then(Value::as_str) {
            Some(value) if !value.is_empty() => Some(value.to_string()),
            _ => {
                return Ok(invalid_arg(
                    "expected_models_revision",
                    "is required for append, replace, and remove; inspect first",
                ))
            }
        }
    } else {
        None
    };
    let live_reference = reference.clone();
    let revision_board = board.clone();
    let live = with_bound_board_ipc_classified(ctx, &board, move |client, document| {
        let snapshot = client.footprint_3d_model_snapshot_in(document.clone(), &live_reference);
        let Some(edit) = edit else {
            return Ok(LiveResult::Snapshot(snapshot));
        };
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(error) => return Ok(LiveResult::Snapshot(Err(error))),
        };
        if expected_revision.as_deref()
            != Some(models_revision(&revision_board, &snapshot).as_str())
        {
            return Ok(LiveResult::Conflict(snapshot));
        }
        Ok(LiveResult::Edited(client.edit_footprint_3d_models_in(
            document,
            &live_reference,
            snapshot,
            edit,
        )))
    })
    .await?;

    let live = match bound(live) {
        Ok(value) => value,
        Err(refusal) => return Ok(refusal),
    };

    match live {
        LiveResult::Snapshot(Ok(snapshot)) => {
            Ok(snapshot_result("inspected", false, &board, &snapshot))
        }
        LiveResult::Snapshot(Err(error)) | LiveResult::Edited(Err(error)) => {
            Ok(footprint_error(error, &reference))
        }
        LiveResult::Conflict(snapshot) => {
            let actual = models_revision(&board, &snapshot);
            Ok(CallToolResult::error_kind(
                ToolErrorKind::StaleTarget {
                    target: format!("{} footprint {reference}", board.display()),
                    reason: format!("3D-model revision is now {actual}"),
                },
                format!(
                    "The placed footprint's 3D-model list changed after inspection. Re-inspect and retry with revision {actual}."
                ),
            ))
        }
        LiveResult::Edited(Ok(IpcFootprint3DModelEditOutcome::Applied {
            after, changed, ..
        })) => Ok(snapshot_result(
            if changed { "applied" } else { "unchanged" },
            changed,
            &board,
            &after,
        )),
        LiveResult::Edited(Ok(IpcFootprint3DModelEditOutcome::Conflict { observed, .. })) => {
            let actual = models_revision(&board, &observed);
            Ok(CallToolResult::error_kind(
                ToolErrorKind::StaleTarget {
                    target: format!("{} footprint {reference}", board.display()),
                    reason: format!("3D-model list changed immediately before mutation; revision is now {actual}"),
                },
                format!("The model list changed before KiCad could apply the edit. Re-inspect and retry with revision {actual}."),
            ))
        }
        LiveResult::Edited(Ok(IpcFootprint3DModelEditOutcome::Uncertain {
            reason, ..
        })) => Ok(CallToolResult::error_kind(
            ToolErrorKind::MutationOutcomeUncertain {
                operation: "set_placed_footprint_models".to_string(),
                path: board.display().to_string(),
                reason: reason.clone(),
            },
            format!(
                "KiCad may have changed footprint {reference}, but fresh readback did not prove the requested model list. Inspect before retrying. {reason}"
            ),
        )),
    }
}

/// The board-bound value, or the refusal for a board KiCad could not serve.
fn bound<T>(live: Result<BoardBinding<T>, konnect_ipc::IpcFailure>) -> Result<T, CallToolResult> {
    match live {
        Ok(BoardBinding::Bound(value)) => Ok(value),
        Ok(BoardBinding::Unserved { message, .. }) => Err(CallToolResult::error_kind(
            ToolErrorKind::EditorUnavailable {
                editor: "pcb".to_string(),
                reason: message.clone(),
            },
            format!("KiCad must be running with the requested board open: {message}"),
        )),
        Err(konnect_ipc::IpcFailure::Target { error, .. }) => Err(ipc_target_error_result(&error)),
        Err(error) => Err(CallToolResult::error_kind(
            ToolErrorKind::EditorUnavailable {
                editor: "pcb".to_string(),
                reason: error.message().to_string(),
            },
            format!("KiCad could not serve the requested live-board operation: {error}"),
        )),
    }
}

/// Arguments that only `replace_paths` reads.
const PATH_ARGUMENTS: [&str; 5] = [
    "path_prefix",
    "path_replacements",
    "references",
    "dry_run",
    "expected_plan_revision",
];

/// Which model paths to change, and to what.
#[derive(Debug, Clone, PartialEq)]
enum PathRule {
    Prefix { from: String, to: String },
    Exact(Vec<(String, String)>),
}

impl PathRule {
    /// The new path, or `None` for a path this rule leaves alone.
    fn apply(&self, path: &str) -> Option<String> {
        let changed = match self {
            Self::Prefix { from, to } => path
                .strip_prefix(from.as_str())
                .map(|rest| format!("{to}{rest}")),
            Self::Exact(pairs) => pairs
                .iter()
                .find(|(from, _)| from == path)
                .map(|(_, to)| to.clone()),
        };
        changed.filter(|changed| changed != path)
    }
}

fn parse_path_rule(args: &Value) -> Result<PathRule, CallToolResult> {
    let pair = |value: &Value, field: &str| {
        let text = |key: &str| {
            value[key]
                .as_str()
                .filter(|text| !text.contains('\0'))
                .map(str::to_string)
                .ok_or_else(|| {
                    invalid_arg(&format!("{field}.{key}"), "must be a string without NUL")
                })
        };
        let (from, to) = (text("from")?, text("to")?);
        if from.is_empty() {
            return Err(invalid_arg(&format!("{field}.from"), "must not be empty"));
        }
        Ok((from, to))
    };
    match (&args["path_prefix"], &args["path_replacements"]) {
        (Value::Null, Value::Null) => Err(invalid_arg(
            "path_prefix",
            "mode replace_paths needs either path_prefix or path_replacements",
        )),
        (prefix, Value::Null) => {
            let (from, to) = pair(prefix, "path_prefix")?;
            Ok(PathRule::Prefix { from, to })
        }
        (Value::Null, list) => {
            let list = list
                .as_array()
                .filter(|list| !list.is_empty())
                .ok_or_else(|| invalid_arg("path_replacements", "must be a non-empty array"))?;
            let mut pairs: Vec<(String, String)> = Vec::with_capacity(list.len());
            for (index, value) in list.iter().enumerate() {
                let field = format!("path_replacements[{index}]");
                let (from, to) = pair(value, &field)?;
                if to.trim().is_empty() {
                    return Err(invalid_arg(&format!("{field}.to"), "must not be empty"));
                }
                if pairs.iter().any(|(earlier, _)| *earlier == from) {
                    return Err(invalid_arg(
                        &format!("{field}.from"),
                        "names a path an earlier entry already replaces",
                    ));
                }
                pairs.push((from, to));
            }
            Ok(PathRule::Exact(pairs))
        }
        _ => Err(invalid_arg(
            "path_replacements",
            "cannot be combined with path_prefix",
        )),
    }
}

/// What a rule does to the footprints of one board.
#[derive(Debug)]
struct PathPlan {
    edits: Vec<IpcFootprint3DModelPathEdit>,
    /// Exact old paths no footprint in scope uses.
    unmatched: Vec<String>,
}

impl PathPlan {
    fn new(
        rule: &PathRule,
        references: Option<&[String]>,
        footprints: Vec<IpcFootprint3DModelSnapshot>,
    ) -> Result<Self, CallToolResult> {
        if let Some(references) = references {
            let missing: Vec<&str> = references
                .iter()
                .filter(|reference| !footprints.iter().any(|held| held.reference == **reference))
                .map(String::as_str)
                .collect();
            if !missing.is_empty() {
                let missing = missing.join(", ");
                return Err(CallToolResult::error_kind(
                    ToolErrorKind::StaleTarget {
                        target: missing.clone(),
                        reason: "no placed footprint has this exact reference".to_string(),
                    },
                    format!("No placed footprint on the board has reference: {missing}"),
                ));
            }
        }
        let scope: Vec<_> = footprints
            .into_iter()
            .filter(|held| references.is_none_or(|wanted| wanted.contains(&held.reference)))
            .collect();
        let unmatched = match rule {
            PathRule::Prefix { .. } => Vec::new(),
            PathRule::Exact(pairs) => pairs
                .iter()
                .map(|(from, _)| from)
                .filter(|from| {
                    !scope
                        .iter()
                        .flat_map(|held| &held.models)
                        .any(|model| model.filename == **from)
                })
                .cloned()
                .collect(),
        };
        let mut edits = Vec::new();
        for before in scope {
            let new_paths: Vec<Option<String>> = before
                .models
                .iter()
                .map(|model| rule.apply(&model.filename))
                .collect();
            if new_paths.iter().all(Option::is_none) {
                continue;
            }
            if new_paths
                .iter()
                .flatten()
                .any(|path| path.trim().is_empty())
            {
                return Err(invalid_arg(
                    "path_prefix.to",
                    &format!("would leave a model of {} without a path", before.reference),
                ));
            }
            let paths = new_paths
                .into_iter()
                .zip(&before.models)
                .map(|(path, model)| path.unwrap_or_else(|| model.filename.clone()))
                .collect();
            edits.push(IpcFootprint3DModelPathEdit { before, paths });
        }
        // KiCad does not promise an order, and the revision must not depend on it.
        edits.sort_by(|a, b| {
            (&a.before.reference, &a.before.kiid).cmp(&(&b.before.reference, &b.before.kiid))
        });
        Ok(PathPlan { edits, unmatched })
    }

    /// Covers the complete model state of every footprint the plan touches, so
    /// any change to it, or to which footprints match, is a different plan.
    fn revision(&self, board: &std::path::Path) -> String {
        let mut hasher = Sha256::new();
        hasher.update(board.to_string_lossy().as_bytes());
        hasher.update([0]);
        hasher.update(serde_json::to_vec(&self.edits).expect("model path plans serialize"));
        format!("{:x}", hasher.finalize())
    }

    fn result(&self, status: &str, applied: bool, board: &std::path::Path) -> CallToolResult {
        let changes: Vec<Value> = self
            .edits
            .iter()
            .flat_map(|edit| {
                edit.before
                    .models
                    .iter()
                    .zip(&edit.paths)
                    .enumerate()
                    .filter(|(_, (model, path))| model.filename != **path)
                    .map(|(index, (model, path))| {
                        json!({
                            "reference": edit.before.reference,
                            "kiid": edit.before.kiid,
                            "model_index": index,
                            "from": model.filename,
                            "to": path,
                        })
                    })
            })
            .collect();
        CallToolResult::json(&json!({
            "status": status,
            "source": "ipc",
            "applied": applied,
            "plan_revision": self.revision(board),
            "footprint_count": self.edits.len(),
            "change_count": changes.len(),
            "changes": changes,
            "unmatched_paths": self.unmatched,
            "undo": if applied { Value::String("one KiCad undo step".to_string()) } else { Value::Null }
        }))
    }
}

enum PathsResult {
    Refused(CallToolResult),
    Planned(PathPlan),
    Stale { actual: String },
    Sent(PathPlan, IpcFootprint3DModelPathsOutcome),
}

async fn replace_paths(
    args: &Value,
    ctx: &ToolContext,
    board: std::path::PathBuf,
) -> anyhow::Result<CallToolResult> {
    for (field, reason) in [
        ("reference", "mode replace_paths takes references instead"),
        ("model", "is not used by mode replace_paths"),
        ("model_index", "is not used by mode replace_paths"),
        (
            "expected_models_revision",
            "mode replace_paths takes expected_plan_revision instead",
        ),
    ] {
        if !args[field].is_null() {
            return Ok(invalid_arg(field, reason));
        }
    }
    let rule = match parse_path_rule(args) {
        Ok(rule) => rule,
        Err(refusal) => return Ok(refusal),
    };
    let references = match opt_str_list(args, "references") {
        Ok(references) => references,
        Err(refusal) => return Ok(refusal),
    };
    let dry_run = match &args["dry_run"] {
        Value::Null => true,
        Value::Bool(value) => *value,
        _ => return Ok(invalid_arg("dry_run", "must be a boolean")),
    };
    let expected_revision = opt_str(args, "expected_plan_revision").map(str::to_string);
    if !dry_run && expected_revision.is_none() {
        return Ok(invalid_arg(
            "expected_plan_revision",
            "is required when dry_run is false; do a dry run first",
        ));
    }

    let plan_board = board.clone();
    let live = with_bound_board_ipc_classified(ctx, &board, move |client, document| {
        let footprints = client.footprint_3d_model_snapshots_in(document.clone())?;
        let plan = match PathPlan::new(&rule, references.as_deref(), footprints) {
            Ok(plan) => plan,
            Err(refusal) => return Ok(PathsResult::Refused(refusal)),
        };
        let actual = plan.revision(&plan_board);
        if expected_revision.is_some_and(|expected| expected != actual) {
            return Ok(PathsResult::Stale { actual });
        }
        if dry_run || plan.edits.is_empty() {
            return Ok(PathsResult::Planned(plan));
        }
        let outcome = client.set_footprint_3d_model_paths_in(document, &plan.edits)?;
        Ok(PathsResult::Sent(plan, outcome))
    })
    .await?;
    let live = match bound(live) {
        Ok(live) => live,
        Err(refusal) => return Ok(refusal),
    };

    let stale = |reason: String| {
        CallToolResult::error_kind(
            ToolErrorKind::StaleTarget {
                target: board.display().to_string(),
                reason: reason.clone(),
            },
            format!("Nothing was changed: {reason}. Do a new dry run and review it."),
        )
    };
    Ok(match live {
        PathsResult::Refused(refusal) => refusal,
        PathsResult::Planned(plan) => {
            let status = if plan.edits.is_empty() {
                "unchanged"
            } else {
                "planned"
            };
            plan.result(status, false, &board)
        }
        PathsResult::Stale { actual } => stale(format!(
            "the board's 3D models or the requested paths differ from the reviewed plan, whose \
             revision would now be {actual}"
        )),
        PathsResult::Sent(plan, IpcFootprint3DModelPathsOutcome::Applied { .. }) => {
            plan.result("applied", true, &board)
        }
        PathsResult::Sent(_, IpcFootprint3DModelPathsOutcome::Conflict { footprints }) => {
            stale(format!(
                "the 3D models of {} changed immediately before the update",
                footprints.join(", ")
            ))
        }
        PathsResult::Sent(_, IpcFootprint3DModelPathsOutcome::Uncertain { footprints, reason }) => {
            CallToolResult::error_kind(
                ToolErrorKind::MutationOutcomeUncertain {
                    operation: "set_placed_footprint_models".to_string(),
                    path: board.display().to_string(),
                    reason: reason.clone(),
                },
                format!(
                    "Not confirmed for {}: {reason}. Do a dry run to see what still has its old \
                     path before retrying.",
                    footprints.join(", ")
                ),
            )
        }
    })
}

fn parse_edit(args: &Value, mode: &str) -> Result<Option<IpcFootprint3DModelEdit>, CallToolResult> {
    let index = || {
        args.get("model_index")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| invalid_arg("model_index", "is required for replace and remove"))
    };
    let model = || {
        args.get("model")
            .ok_or_else(|| invalid_arg("model", "is required for append and replace"))
            .and_then(parse_model)
    };
    match mode {
        "inspect" => Ok(None),
        "append" => Ok(Some(IpcFootprint3DModelEdit::Append { model: model()? })),
        "replace" => Ok(Some(IpcFootprint3DModelEdit::Replace {
            index: index()?,
            model: model()?,
        })),
        "remove" => Ok(Some(IpcFootprint3DModelEdit::Remove { index: index()? })),
        _ => Err(invalid_arg(
            "mode",
            "must be inspect, append, replace, remove, or replace_paths",
        )),
    }
}

fn parse_model(value: &Value) -> Result<IpcFootprint3DModel, CallToolResult> {
    let path = value
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if path.trim().is_empty() || path.contains('\0') {
        return Err(invalid_arg(
            "model.path",
            "must be non-empty and contain no NUL",
        ));
    }
    let offset_mm = parse_vector(value.get("offset_mm"), 0.0, "model.offset_mm")?;
    let rotation_degrees =
        parse_vector(value.get("rotation_degrees"), 0.0, "model.rotation_degrees")?;
    let scale = parse_vector(value.get("scale"), 1.0, "model.scale")?;
    let opacity = value.get("opacity").and_then(Value::as_f64).unwrap_or(1.0);
    if !opacity.is_finite() || !(0.0..=1.0).contains(&opacity) {
        return Err(invalid_arg(
            "model.opacity",
            "must be finite and between 0 and 1",
        ));
    }
    Ok(IpcFootprint3DModel {
        filename: path.to_string(),
        offset_mm,
        rotation_degrees,
        scale,
        visible: value
            .get("visible")
            .and_then(Value::as_bool)
            .unwrap_or(true),
        opacity,
    })
}

fn parse_vector(
    value: Option<&Value>,
    default: f64,
    field: &str,
) -> Result<IpcVector3, CallToolResult> {
    let component = |name| {
        value
            .and_then(|value| value.get(name))
            .and_then(Value::as_f64)
            .unwrap_or(default)
    };
    let vector = IpcVector3 {
        x: component("x"),
        y: component("y"),
        z: component("z"),
    };
    if [vector.x, vector.y, vector.z]
        .into_iter()
        .all(f64::is_finite)
    {
        Ok(vector)
    } else {
        Err(invalid_arg(field, "components must be finite numbers"))
    }
}

fn models_revision(board: &std::path::Path, snapshot: &IpcFootprint3DModelSnapshot) -> String {
    let mut hasher = Sha256::new();
    hasher.update(board.to_string_lossy().as_bytes());
    hasher.update([0]);
    hasher.update(snapshot.reference.as_bytes());
    hasher.update([0]);
    hasher.update(snapshot.kiid.as_bytes());
    hasher.update([0]);
    hasher.update(serde_json::to_vec(&snapshot.models).expect("model snapshots serialize"));
    format!("{:x}", hasher.finalize())
}

fn snapshot_result(
    status: &str,
    applied: bool,
    board: &std::path::Path,
    snapshot: &IpcFootprint3DModelSnapshot,
) -> CallToolResult {
    let models = snapshot
        .models
        .iter()
        .enumerate()
        .map(|(index, model)| json!({ "index": index, "model": model }))
        .collect::<Vec<_>>();
    CallToolResult::json(&json!({
        "status": status,
        "source": "ipc",
        "applied": applied,
        "reference": snapshot.reference,
        "kiid": snapshot.kiid,
        "models_revision": models_revision(board, snapshot),
        "models": models,
        "model_count": models.len(),
        "undo": if applied { Value::String("one KiCad undo step".to_string()) } else { Value::Null }
    }))
}

fn footprint_error(error: Error, reference: &str) -> CallToolResult {
    if let Some(target) = error.downcast_ref::<FootprintTargetError>() {
        return match target {
            FootprintTargetError::Missing { .. } => CallToolResult::error_kind(
                ToolErrorKind::StaleTarget {
                    target: reference.to_string(),
                    reason: "no placed footprint has this exact reference".to_string(),
                },
                target.to_string(),
            ),
            FootprintTargetError::Ambiguous { matches, .. } => CallToolResult::error_kind(
                ToolErrorKind::AmbiguousTarget {
                    target: reference.to_string(),
                    candidates: (0..*matches)
                        .map(|index| format!("match {index}"))
                        .collect(),
                },
                target.to_string(),
            ),
        };
    }
    CallToolResult::error_kind(
        ToolErrorKind::HandlerError {
            reason: format!("{error:#}"),
        },
        format!("Placed-footprint 3D-model operation failed: {error:#}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use konnect_ipc::gen::kiapi;
    use prost::Message;

    fn snapshot(path: &str) -> IpcFootprint3DModelSnapshot {
        IpcFootprint3DModelSnapshot {
            reference: "U1".to_string(),
            kiid: "abc".to_string(),
            models: vec![IpcFootprint3DModel {
                filename: path.to_string(),
                offset_mm: IpcVector3 {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                },
                rotation_degrees: IpcVector3 {
                    x: 0.0,
                    y: 0.0,
                    z: 0.0,
                },
                scale: IpcVector3 {
                    x: 1.0,
                    y: 1.0,
                    z: 1.0,
                },
                visible: true,
                opacity: 1.0,
            }],
        }
    }

    #[test]
    fn revision_tracks_exact_ordered_model_state() {
        assert_eq!(
            models_revision(std::path::Path::new("board.kicad_pcb"), &snapshot("a.step")),
            models_revision(std::path::Path::new("board.kicad_pcb"), &snapshot("a.step"))
        );
        assert_ne!(
            models_revision(std::path::Path::new("board.kicad_pcb"), &snapshot("a.step")),
            models_revision(std::path::Path::new("board.kicad_pcb"), &snapshot("b.step"))
        );
    }

    #[test]
    fn mutation_modes_require_their_exact_arguments() {
        assert!(parse_edit(&json!({}), "inspect").unwrap().is_none());
        assert!(parse_edit(&json!({}), "append").is_err());
        assert!(parse_edit(&json!({ "model": { "path": "x.step" } }), "replace").is_err());
        assert!(parse_edit(&json!({}), "remove").is_err());
    }

    #[test]
    fn model_defaults_are_complete_and_invalid_values_are_refused() {
        let model = parse_model(&json!({ "path": "x.step" })).unwrap();
        assert_eq!(
            model.scale,
            IpcVector3 {
                x: 1.0,
                y: 1.0,
                z: 1.0
            }
        );
        assert_eq!(model.opacity, 1.0);
        assert!(parse_model(&json!({ "path": "x.step", "opacity": 2.0 })).is_err());
        assert!(parse_model(&json!({ "path": "" })).is_err());
    }

    type Shared<T> = std::sync::Arc<std::sync::Mutex<Vec<T>>>;

    /// A KiCad holding `count` copies of `R1` as KiCad 10 sent it over IPC,
    /// each with its own KIID, reference and model path, and a model whose
    /// other properties are unusual. Returns
    /// the footprints it holds and the changing commands it received.
    fn board_with_models(
        board: &std::path::Path,
        count: usize,
    ) -> (
        crate::test_support::MockIpcServer,
        Shared<kiapi::board::types::FootprintInstance>,
        Shared<String>,
    ) {
        use std::sync::{Arc, Mutex};
        let template = kiapi::board::types::FootprintInstance::decode(
            include_bytes!("../../tests/fixtures/issue_474_r1.ipc.bin").as_slice(),
        )
        .unwrap();
        let vector = |x_nm| kiapi::common::types::Vector3D {
            x_nm,
            y_nm: -2.5,
            z_nm: 0.75,
        };
        let footprints = (1..=count)
            .map(|number| {
                let mut footprint = template.clone();
                footprint.id = Some(kiapi::common::types::Kiid {
                    value: format!("kiid-{number}"),
                });
                let text = footprint.reference_field.as_mut().unwrap();
                text.text.as_mut().unwrap().text.as_mut().unwrap().text = format!("R{number}");
                let items = &mut footprint.definition.as_mut().unwrap().items;
                items.retain(|item| !konnect_ipc::builders::any_is(item, MODEL));
                items.push(konnect_ipc::builders::pack_any(
                    &kiapi::board::types::Footprint3DModel {
                        filename: format!("${{KIPRJMOD}}/old/part{number}.step"),
                        scale: Some(vector(1.5)),
                        rotation: Some(vector(90.0)),
                        offset: Some(vector(0.1)),
                        visible: number % 2 == 0,
                        opacity: 0.25,
                    },
                    MODEL,
                ));
                footprint
            })
            .collect::<Vec<_>>();
        let held = Arc::new(Mutex::new(footprints));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let (state, log) = (Arc::clone(&held), Arc::clone(&commands));
        let server =
            crate::tools::pcb_board::board_mock::spawn_kicad_holding_board(board, move |command| {
                let name = command.type_url.rsplit('.').next().unwrap().to_string();
                let mut held = state.lock().unwrap();
                let reply = match name.as_str() {
                    "GetItems" => Some(konnect_ipc::builders::pack_any(
                        &kiapi::common::commands::GetItemsResponse {
                            header: None,
                            status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                            items: held
                                .iter()
                                .map(|item| konnect_ipc::builders::pack_any(item, FOOTPRINT))
                                .collect(),
                        },
                        "kiapi.common.commands.GetItemsResponse",
                    )),
                    "BeginCommit" => Some(konnect_ipc::builders::pack_any(
                        &kiapi::common::commands::BeginCommitResponse {
                            id: Some(kiapi::common::types::Kiid {
                                value: "commit".to_string(),
                            }),
                        },
                        "kiapi.common.commands.BeginCommitResponse",
                    )),
                    "EndCommit" => Some(konnect_ipc::builders::pack_any(
                        &kiapi::common::commands::EndCommitResponse {},
                        "kiapi.common.commands.EndCommitResponse",
                    )),
                    "UpdateItems" => {
                        let update =
                            kiapi::common::commands::UpdateItems::decode(command.value.as_slice())
                                .unwrap();
                        let updated_items = update
                            .items
                            .into_iter()
                            .map(|item| {
                                let footprint = kiapi::board::types::FootprintInstance::decode(
                                    item.value.as_slice(),
                                )
                                .unwrap();
                                let slot = held
                                    .iter_mut()
                                    .find(|existing| existing.id == footprint.id)
                                    .unwrap();
                                *slot = footprint;
                                kiapi::common::commands::ItemUpdateResult {
                                    status: Some(kiapi::common::commands::ItemStatus {
                                        code: kiapi::common::commands::ItemStatusCode::IscOk as i32,
                                        error_message: String::new(),
                                    }),
                                    item: Some(item),
                                }
                            })
                            .collect();
                        Some(konnect_ipc::builders::pack_any(
                            &kiapi::common::commands::UpdateItemsResponse {
                                header: None,
                                status: kiapi::common::types::ItemRequestStatus::IrsOk as i32,
                                updated_items,
                            },
                            "kiapi.common.commands.UpdateItemsResponse",
                        ))
                    }
                    _ => None,
                };
                if !name.starts_with("Get") {
                    log.lock().unwrap().push(name);
                }
                reply
            });
        (server, held, commands)
    }

    const FOOTPRINT: &str = "kiapi.board.types.FootprintInstance";
    const MODEL: &str = "kiapi.board.types.Footprint3DModel";

    fn models_of(
        footprint: &kiapi::board::types::FootprintInstance,
    ) -> Vec<kiapi::board::types::Footprint3DModel> {
        let items = &footprint.definition.as_ref().unwrap().items;
        items
            .iter()
            .filter(|item| konnect_ipc::builders::any_is(item, MODEL))
            .map(|item| {
                kiapi::board::types::Footprint3DModel::decode(item.value.as_slice()).unwrap()
            })
            .collect()
    }

    async fn call(ctx: &ToolContext, args: Value) -> (bool, Value) {
        let result = handle_set_placed_footprint_models(&args, ctx)
            .await
            .unwrap();
        let crate::mcp::protocol::ToolContent::Text { text } = &result.content[0] else {
            panic!("text result")
        };
        (result.is_error, serde_json::from_str(text).unwrap())
    }

    /// The reported case: a library folder moved, and 30 footprints name it.
    #[tokio::test]
    async fn a_moved_library_folder_is_one_reviewed_plan_and_one_undo_step() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::write(&board, "").unwrap();
        let (server, held, commands) = board_with_models(&board, 30);
        let ctx = crate::tools::pcb_board::board_mock::ctx_talking_to(server.address().to_string());
        let before = held.lock().unwrap().clone();
        let mut args = json!({
            "board": board,
            "mode": "replace_paths",
            "path_prefix": { "from": "${KIPRJMOD}/old/", "to": "${KIPRJMOD}/lib/3d/" }
        });

        let (failed, plan) = call(&ctx, args.clone()).await;
        assert!(!failed, "{plan}");
        assert_eq!(plan["status"], "planned");
        assert_eq!(plan["applied"], false);
        assert_eq!(plan["change_count"], 30);
        assert_eq!(plan["changes"][0]["from"], "${KIPRJMOD}/old/part1.step");
        assert_eq!(plan["changes"][0]["to"], "${KIPRJMOD}/lib/3d/part1.step");
        assert!(commands.lock().unwrap().is_empty(), "a dry run only reads");

        args["dry_run"] = json!(false);
        let (failed, refusal) = call(&ctx, args.clone()).await;
        assert!(failed);
        assert_eq!(refusal["error"]["field"], "expected_plan_revision");

        args["expected_plan_revision"] = plan["plan_revision"].clone();
        let (failed, applied) = call(&ctx, args.clone()).await;
        assert!(!failed, "{applied}");
        assert_eq!(applied["status"], "applied");
        assert_eq!(applied["changes"], plan["changes"]);
        assert_eq!(
            *commands.lock().unwrap(),
            ["BeginCommit", "UpdateItems", "EndCommit"]
        );
        for (before, after) in before.iter().zip(held.lock().unwrap().iter()) {
            let (old, new) = (&models_of(before)[0], &models_of(after)[0]);
            assert_eq!(new.filename, old.filename.replace("/old/", "/lib/3d/"));
            let restored = kiapi::board::types::Footprint3DModel {
                filename: old.filename.clone(),
                ..new.clone()
            };
            assert_eq!(restored, *old, "only the path may change");
        }

        // The reviewed plan is spent, and there is nothing left to change.
        let (failed, stale) = call(&ctx, args.clone()).await;
        assert!(failed);
        assert_eq!(stale["error"]["kind"], "stale_target");
        args["dry_run"] = json!(true);
        args["expected_plan_revision"] = Value::Null;
        assert_eq!(call(&ctx, args).await.1["status"], "unchanged");
    }

    #[tokio::test]
    async fn a_board_that_changed_after_the_dry_run_is_refused_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::write(&board, "").unwrap();
        let (server, held, commands) = board_with_models(&board, 3);
        let ctx = crate::tools::pcb_board::board_mock::ctx_talking_to(server.address().to_string());
        let mut args = json!({
            "board": board,
            "mode": "replace_paths",
            "path_prefix": { "from": "${KIPRJMOD}/old/", "to": "new/" }
        });
        let (_, plan) = call(&ctx, args.clone()).await;
        // Same paths, but someone hid or showed a model in the meantime.
        {
            let mut held = held.lock().unwrap();
            let items = &mut held[1].definition.as_mut().unwrap().items;
            let item = items.last_mut().unwrap();
            let mut model =
                kiapi::board::types::Footprint3DModel::decode(item.value.as_slice()).unwrap();
            model.visible = !model.visible;
            *item = konnect_ipc::builders::pack_any(&model, MODEL);
        }
        args["dry_run"] = json!(false);
        args["expected_plan_revision"] = plan["plan_revision"].clone();
        let (failed, refusal) = call(&ctx, args).await;
        assert!(failed);
        assert_eq!(refusal["error"]["kind"], "stale_target", "{refusal}");
        assert!(commands.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn exact_paths_and_references_limit_what_changes() {
        let dir = tempfile::tempdir().unwrap();
        let board = dir.path().join("board.kicad_pcb");
        std::fs::write(&board, "").unwrap();
        let (server, _held, _) = board_with_models(&board, 3);
        let ctx = crate::tools::pcb_board::board_mock::ctx_talking_to(server.address().to_string());
        let mut args = json!({
            "board": board,
            "mode": "replace_paths",
            "path_replacements": [
                { "from": "${KIPRJMOD}/old/part1.step", "to": "a.step" },
                { "from": "${KIPRJMOD}/old/part2.step", "to": "b.step" },
                { "from": "${KIPRJMOD}/old/part", "to": "not-a-prefix" }
            ],
            "references": ["R2", "R3"]
        });
        let (failed, plan) = call(&ctx, args.clone()).await;
        assert!(!failed, "{plan}");
        assert_eq!(plan["change_count"], 1, "{plan}");
        assert_eq!(plan["changes"][0]["reference"], "R2");
        assert_eq!(
            plan["unmatched_paths"],
            json!(["${KIPRJMOD}/old/part1.step", "${KIPRJMOD}/old/part"])
        );

        args["references"] = json!(["R2", "R99"]);
        let (failed, refusal) = call(&ctx, args).await;
        assert!(failed);
        assert_eq!(refusal["error"]["target"], "R99");
    }

    #[tokio::test]
    async fn bulk_and_single_arguments_do_not_mix() {
        let ctx = crate::tools::pcb_board::board_mock::ctx_talking_to(String::new());
        let prefix = json!({ "from": "a/", "to": "b/" });
        let exact = json!([{ "from": "a", "to": "b" }]);
        let twice = json!([{ "from": "a", "to": "b" }, { "from": "a", "to": "c" }]);
        let blank = json!([{ "from": "a", "to": " " }]);
        for (args, field) in [
            (json!({ "mode": "replace_paths" }), "path_prefix"),
            (
                json!({ "mode": "replace_paths", "path_prefix": prefix, "path_replacements": exact }),
                "path_replacements",
            ),
            (
                json!({ "mode": "replace_paths", "path_prefix": prefix, "reference": "R1" }),
                "reference",
            ),
            (
                json!({ "mode": "replace_paths", "path_replacements": twice }),
                "path_replacements[1].from",
            ),
            (
                json!({ "mode": "replace_paths", "path_replacements": blank }),
                "path_replacements[0].to",
            ),
            (
                json!({ "mode": "inspect", "reference": "R1", "path_prefix": prefix }),
                "path_prefix",
            ),
            (json!({ "mode": "inspect" }), "reference"),
        ] {
            let mut args = args;
            args["board"] = json!("/boards/a.kicad_pcb");
            let (failed, refusal) = call(&ctx, args).await;
            assert!(failed);
            assert_eq!(refusal["error"]["field"], field, "{refusal}");
        }
    }
}
