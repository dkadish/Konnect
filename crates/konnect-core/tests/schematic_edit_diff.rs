//! What a tool call may change in a schematic KiCad 10 wrote
//! (dkadish/Konnect#7). The served tools reach the file by several routes, the
//! typed model, item commands and text splices, so each is driven here through
//! its registered handler.

use konnect_core::router::registry::tools_for;
use konnect_core::router::ToolRouter;
use konnect_core::tools::{ServerConfig, ToolContext};
use serde_json::{json, Value};
use std::sync::Arc;

const SHEET: &str =
    include_str!("../../konnect-schematic-editor/tests/fixtures/untouched_items_kicad10.kicad_sch");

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

async fn call(source: &str, toolset: &str, tool: &str, mut args: Value) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sheet.kicad_sch");
    std::fs::write(&path, source).unwrap();
    args["schematic"] = json!(path.display().to_string());
    let definition = tools_for(toolset)
        .unwrap()
        .into_iter()
        .find(|definition| definition.name == tool)
        .unwrap();
    let result = (definition.handler)(&args, context()).await.unwrap();
    assert!(!result.is_error, "{tool}: {:?}", result.content);
    std::fs::read_to_string(&path).unwrap()
}

/// Lines only in `before` and lines only in `after`, by longest common
/// subsequence, as a version-control diff counts them.
fn diff<'a>(before: &'a str, after: &'a str) -> (Vec<&'a str>, Vec<&'a str>) {
    let a: Vec<&str> = before.split_inclusive('\n').collect();
    let b: Vec<&str> = after.split_inclusive('\n').collect();
    let mut common = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            common[i][j] = if a[i] == b[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let (mut removed, mut added) = (vec![], vec![]);
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if j == b.len() || (i < a.len() && common[i + 1][j] >= common[i][j + 1]) {
            removed.push(a[i]);
            i += 1;
        } else {
            added.push(b[j]);
            j += 1;
        }
    }
    (removed, added)
}

#[tokio::test]
async fn an_edit_changes_only_the_lines_it_is_about() {
    // (toolset, tool, arguments, lines removed, lines added)
    let cases = [
        (
            "sch_components",
            "edit_schematic_component",
            json!({ "reference": "R1", "value": "4k7" }),
            1,
            1,
        ),
        (
            "sch_components",
            "move_schematic_component",
            json!({ "reference": "R1", "x": 50.8, "y": 50.8 }),
            // The body and its five fields.
            6,
            6,
        ),
        (
            "sch_hierarchy",
            "edit_sheet",
            json!({ "sheet_name": "test", "new_name": "supply" }),
            1,
            1,
        ),
        (
            "sch_hierarchy",
            "set_schematic_page",
            json!({ "size": "A3" }),
            1,
            1,
        ),
        (
            "sch_wiring",
            "add_wire",
            json!({ "x1": 25.4, "y1": 25.4, "x2": 50.8, "y2": 25.4 }),
            0,
            6,
        ),
        (
            "sch_wiring",
            "add_junction",
            json!({ "x": 25.4, "y": 25.4 }),
            0,
            5,
        ),
        (
            "sch_wiring",
            "add_schematic_net_label",
            json!({ "net": "NEW", "x": 25.4, "y": 25.4 }),
            0,
            10,
        ),
        // Splices text rather than going through the model.
        (
            "sch_bus",
            "add_bus",
            json!({ "x1": 25.4, "y1": 25.4, "x2": 50.8, "y2": 25.4 }),
            0,
            10,
        ),
    ];

    for source in [SHEET.to_owned(), SHEET.replace('\n', "\r\n")] {
        let crlf = source.contains("\r\n");
        for (toolset, tool, args, most_removed, most_added) in &cases {
            let after = call(&source, toolset, tool, args.clone()).await;
            let (removed, added) = diff(&source, &after);
            assert!(
                removed.len() <= *most_removed && added.len() <= *most_added && after != source,
                "{tool} (crlf: {crlf})\nremoved {removed:#?}\nadded {added:#?}"
            );
            for line in after.split_inclusive('\n') {
                assert_eq!(line.ends_with("\r\n"), crlf, "{tool} wrote {line:?}");
            }
        }
    }
}
