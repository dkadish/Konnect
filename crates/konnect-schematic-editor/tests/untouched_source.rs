//! An edit must leave the rest of the file as KiCad wrote it: line endings,
//! item order, attributes and layout (dkadish/Konnect#7).

use konnect_schematic_editor::Schematic;

const SHEET: &str = include_str!("fixtures/untouched_items_kicad10.kicad_sch");

/// Both line endings KiCad writes.
fn sheets() -> [String; 2] {
    [SHEET.to_owned(), SHEET.replace('\n', "\r\n")]
}

fn edited(source: &str, edit: impl FnOnce(&mut Schematic)) -> String {
    let mut sch = Schematic::from_source("sheet.kicad_sch", source).unwrap();
    edit(&mut sch);
    sch.to_source()
}

/// `(removed, added)` lines, line endings included, between two texts whose
/// difference is one contiguous run.
fn changed_run(before: &str, after: &str) -> (Vec<String>, Vec<String>) {
    let before: Vec<&str> = before.split_inclusive('\n').collect();
    let after: Vec<&str> = after.split_inclusive('\n').collect();
    let same = |(a, b): &(&&str, &&str)| a == b;
    let head = before.iter().zip(&after).take_while(same).count();
    let tail = before[head..]
        .iter()
        .rev()
        .zip(after[head..].iter().rev())
        .take_while(same)
        .count();
    let own = |lines: &[&str]| lines.iter().map(|l| (*l).to_owned()).collect();
    (
        own(&before[head..before.len() - tail]),
        own(&after[head..after.len() - tail]),
    )
}

fn assert_line_endings_match(before: &str, after: &str) {
    let crlf = before.contains("\r\n");
    for line in after.split_inclusive('\n') {
        assert_eq!(line.ends_with("\r\n"), crlf, "{line:?}");
    }
}

#[test]
fn saving_without_an_edit_is_byte_identical() {
    for source in sheets() {
        assert_eq!(edited(&source, |_| {}), source);
    }
}

#[test]
fn a_one_field_edit_changes_one_line() {
    for source in sheets() {
        let eol = if source.contains('\r') { "\r\n" } else { "\n" };
        let after = edited(&source, |sch| {
            sch.symbols
                .by_reference_mut("R1")
                .unwrap()
                .set_value_str("4k7");
        });
        assert_eq!(
            changed_run(&source, &after),
            (
                vec![format!("\t\t(property \"Value\" \"1k\"{eol}")],
                vec![format!("\t\t(property \"Value\" \"4k7\"{eol}")]
            )
        );

        let after = edited(&source, |sch| {
            sch.sheets.by_name_mut("test").unwrap().set_name("supply");
        });
        assert_eq!(
            changed_run(&source, &after),
            (
                vec![format!("\t\t(property \"Sheetname\" \"test\"{eol}")],
                vec![format!("\t\t(property \"Sheetname\" \"supply\"{eol}")]
            )
        );

        let after = edited(&source, |sch| {
            sch.symbols.by_reference_mut("R1").unwrap().dnp = true;
        });
        assert_eq!(
            changed_run(&source, &after),
            (
                vec![format!("\t\t(dnp no){eol}")],
                vec![format!("\t\t(dnp yes){eol}")]
            )
        );
    }
}

#[test]
fn a_new_item_is_a_pure_insertion_in_kicads_layout() {
    for source in sheets() {
        let mut uuid = String::new();
        let after = edited(&source, |sch| {
            uuid = sch.add_wire(10.16, 20.32, 30.48, 20.32).uuid.clone();
        });
        assert_line_endings_match(&source, &after);
        let (removed, added) = changed_run(&source, &after);
        assert_eq!(removed, Vec::<String>::new());
        // The run may start at any line that repeats, so compare the block.
        assert_eq!(added.len(), 6, "{added:?}");
        let block = format!(
            "\t(wire\n\t\t(pts\n\t\t\t(xy 10.16 20.32) (xy 30.48 20.32)\n\t\t)\n\t\t(uuid \"{uuid}\")\n\t)\n"
        );
        assert!(after.replace("\r\n", "\n").contains(&block), "{after}");
    }
}

#[test]
fn several_new_items_of_one_kind_keep_their_order() {
    for source in sheets() {
        let after = edited(&source, |sch| {
            for x in [10.16, 20.32, 30.48] {
                sch.add_junction(x, 10.16);
            }
        });
        let sch = Schematic::from_source("sheet.kicad_sch", after).unwrap();
        let xs: Vec<f64> = sch.junctions.iter().map(|j| j.x).collect();
        assert_eq!(xs, [139.7, 10.16, 20.32, 30.48]);
    }
}

#[test]
fn deleting_an_item_removes_only_its_lines() {
    for source in sheets() {
        let after = edited(&source, |sch| {
            sch.texts.retain(|text| text.text != "Second note");
        });
        let (removed, added) = changed_run(&source, &after);
        assert_eq!(added, Vec::<String>::new());
        assert_eq!(removed.len(), 10, "{removed:?}");
        assert!(!after.contains("Second note"));
    }
}

#[test]
fn moving_a_symbol_changes_only_coordinates() {
    for source in sheets() {
        let after = edited(&source, |sch| {
            sch.symbols
                .by_reference_mut("R1")
                .unwrap()
                .translate(2.54, 0.0);
        });
        let (before, after): (Vec<_>, Vec<_>) = (
            source.split_inclusive('\n').collect(),
            after.split_inclusive('\n').collect(),
        );
        assert_eq!(before.len(), after.len());
        let changed: Vec<_> = before.iter().zip(&after).filter(|(a, b)| a != b).collect();
        // The body and its five fields.
        assert_eq!(changed.len(), 6, "{changed:?}");
        for (old, _) in changed {
            assert!(old.trim_start().starts_with("(at "), "{old:?}");
        }
    }
}

/// Tokens the model does not carry survive on an item that is edited, and an
/// item the model cannot read is not dropped.
#[test]
fn content_the_model_cannot_represent_survives_an_edit() {
    let source = SHEET
        .replacen(
            "(uuid \"0a5d8f5e",
            "(future_token 1)\n\t\t(uuid \"0a5d8f5e",
            1,
        )
        .replacen("\t(label \"SENSE\"", "\t(text)\n\t(label \"SENSE\"", 1);
    let after = edited(&source, |sch| {
        for wire in sch.wires.iter_mut() {
            wire.translate(1.27, 0.0);
        }
    });
    assert!(after.contains("(future_token 1)"));
    assert!(after.contains("\t(text)\n"));
    assert!(after.contains("(xy 161.29 190.5) (xy 161.29 200.66)"));
}

/// When the edit cannot be expressed on the existing text, the model wins.
#[test]
fn a_reordering_falls_back_to_writing_the_model() {
    for source in sheets() {
        let after = edited(&source, |sch| sch.texts.reverse());
        assert_line_endings_match(&source, &after);
        let sch = Schematic::from_source("sheet.kicad_sch", after).unwrap();
        let texts: Vec<&str> = sch.texts.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, ["Second note", "Sensor bias"]);
    }
}
