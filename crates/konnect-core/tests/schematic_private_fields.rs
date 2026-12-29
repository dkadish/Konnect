//! KiCad 10 writes a private field as `(property private "Name" "Value" …)`
//! (dkadish/Konnect#35). The fixture was saved by kicad-cli 10.0.8; its R1 has
//! two private fields, `Supplier` and `Stock`.

use konnect_core::router::registry::tools_for;
use konnect_core::router::ToolRouter;
use konnect_core::tools::{ServerConfig, ToolContext};
use konnect_schematic_editor::Schematic;
use serde_json::{json, Value};
use std::sync::Arc;

const SHEET: &str = include_str!("fixtures/private_fields_kicad10.kicad_sch");

fn context() -> Arc<ToolContext> {
    Arc::new(ToolContext::new(
        ServerConfig {
            kicad_cli: String::new(),
            kicad_binary: String::new(),
            ipc_address: String::new(),
            project_dir: None,
            jlcpcb_db_path: None,
            auto_load_toolsets: false,
            eager_toolsets: false,
        },
        Arc::new(ToolRouter::new()),
    ))
}

/// The file after the call, and the call's response.
async fn call(toolset: &str, tool: &str, mut args: Value) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sheet.kicad_sch");
    std::fs::write(&path, SHEET).unwrap();
    args["schematic"] = json!(path.display().to_string());
    let definition = tools_for(toolset)
        .unwrap()
        .into_iter()
        .find(|definition| definition.name == tool)
        .unwrap();
    let result = (definition.handler)(&args, context()).await.unwrap();
    let response = serde_json::to_string(&result.content).unwrap();
    assert!(!result.is_error, "{tool}: {response}");
    (std::fs::read_to_string(&path).unwrap(), response)
}

#[test]
fn the_model_keeps_name_value_and_private_mark() {
    let sch = Schematic::from_source("sheet.kicad_sch", SHEET.to_owned()).unwrap();
    let symbol = &sch.symbols[0];
    assert_eq!(symbol.property("Supplier"), Some("ACME"));
    assert_eq!(symbol.property("Stock"), Some("42"));
    let written = sch.to_model_source();
    for field in [
        r#"(property private "Supplier" "ACME""#,
        r#"(property private "Stock" "42""#,
    ] {
        assert_eq!(written.matches(field).count(), 1, "{field}");
    }
}

#[tokio::test]
async fn editing_a_private_field_changes_only_its_value() {
    let expected = SHEET.replace(r#""Supplier" "ACME""#, r#""Supplier" "Other""#);
    let cases = [
        (
            "sch_components",
            "edit_schematic_component",
            json!({ "reference": "R1", "fields": { "Supplier": "Other" } }),
        ),
        (
            "sch_components",
            "add_component_annotation",
            json!({ "reference": "R1", "key": "Supplier", "value": "Other" }),
        ),
        (
            "sch_batch",
            "batch_edit_schematic_components",
            json!({ "edits": [{ "reference": "R1", "fields": { "Supplier": "Other" } }] }),
        ),
    ];
    for (toolset, tool, args) in cases {
        let (after, _) = call(toolset, tool, args).await;
        assert_eq!(after, expected, "{tool}");
    }
}

#[tokio::test]
async fn a_private_field_is_read_by_its_name() {
    let (after, response) = call(
        "sch_components",
        "get_schematic_component",
        json!({ "reference": "R1" }),
    )
    .await;
    assert_eq!(after, SHEET);
    assert!(
        response.contains("Supplier") && response.contains("ACME"),
        "{response}"
    );
}

/// The two fields used to read as one field named "private" given twice, so
/// every edit of the component was refused.
#[tokio::test]
async fn other_edits_work_on_a_component_with_two_private_fields() {
    let (after, _) = call(
        "sch_components",
        "edit_schematic_component",
        json!({ "reference": "R1", "value": "4k7" }),
    )
    .await;
    assert_eq!(after, SHEET.replace(r#""Value" "1k""#, r#""Value" "4k7""#));
}

#[tokio::test]
async fn a_private_field_can_be_moved() {
    let (after, _) = call(
        "sch_components",
        "edit_schematic_component",
        json!({ "reference": "R1", "field_placements": { "Stock": { "x": 10.0, "y": 20.0 } } }),
    )
    .await;
    let field = "(property private \"Stock\" \"42\"\n\t\t\t(at ";
    assert_eq!(
        after,
        SHEET.replace(
            &format!("{field}139.7 186.69 0)"),
            &format!("{field}10 20 0)")
        )
    );
}
