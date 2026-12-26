//! Nets across the sheets of a schematic hierarchy.
//!
//! [`NetGraph`](super::sch_connectivity::NetGraph) answers for one sheet. A
//! rail is usually drawn on many, so asking each sheet alone whether "its" rail
//! has a capacitor accuses every sheet that only passes the rail through.
//! [`DesignNets`] joins the per-sheet graphs the way KiCad does:
//!
//! - a global label, or a global power symbol, joins its name on every sheet;
//! - a sheet pin joins the hierarchical label of that name inside its sheet.
//!
//! Local labels and `(power local)` symbols stay on their own sheet instance.
//!
//! Buses are not followed. A net that enters a bus whose sheet passes it on is
//! marked by [`DesignNets::continues_through_bus`], so a caller that found
//! nothing on it can say that it did not look everywhere.
//!
//! One sheet is a design of one, so file-scoped callers use the same type.

use crate::tools::placed_pins_by_reference;
use crate::tools::sch_connectivity::{bus_entry_wire_points, net_graph_for, NetRoot};
use konnect_sexp::{
    geometry::point_on_segment,
    schematic::{
        extract_all_net_labels, extract_buses, extract_symbol_instances, extract_wires,
        find_lib_symbol, pin_endpoint, read_schematic, Label, LabelKind, LibPin, SymbolInstance,
        Wire,
    },
    SexpNode,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// One place a schematic file is used. The root's `instance_path` is `/`; each
/// level below appends its sheet symbol's UUID and a slash.
#[derive(Clone)]
pub(crate) struct SchematicSheetInstance {
    pub(crate) path: PathBuf,
    pub(crate) instance_path: String,
}

/// A net of the whole design. Only meaningful within the [`DesignNets`] that
/// issued it, and not stable between runs: never report it or sort on it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NetId(usize);

pub(crate) struct DesignPin {
    pub(crate) pin: LibPin,
    pub(crate) at: (f64, f64),
    pub(crate) net: NetId,
}

/// A placed symbol unit and the pins it draws.
pub(crate) struct DesignUnit {
    pub(crate) instance: SymbolInstance,
    pub(crate) pins: Vec<DesignPin>,
}

pub(crate) struct DesignSheet {
    pub(crate) instance: SchematicSheetInstance,
    pub(crate) symbol_instances: usize,
    pub(crate) units: Vec<DesignUnit>,
    /// Every net-naming item, power symbols included, with its net.
    pub(crate) labels: Vec<(Label, NetId)>,
    pub(crate) sheet_pins: Vec<DesignSheetPin>,
    /// The labels that name a bus. A bus is a bundle and not a net, though
    /// `labels` holds these too.
    pub(crate) bus_labels: Vec<Label>,
}

/// A pin of a sheet symbol, seen from the sheet that holds the symbol.
pub(crate) struct DesignSheetPin {
    pub(crate) at: (f64, f64),
    pub(crate) net: NetId,
    /// Whether the sheet it leads into is part of this [`DesignNets`].
    pub(crate) followed: bool,
}

pub(crate) struct DesignNets {
    /// The sheets that were read, in hierarchy order.
    pub(crate) sheets: Vec<DesignSheet>,
    /// The sheet instances that could not be, and why.
    pub(crate) unread: Vec<(SchematicSheetInstance, anyhow::Error)>,
    /// Whether every sheet of the hierarchy is in `sheets`.
    pub(crate) complete: bool,
    names: HashMap<NetId, String>,
    aliases: HashMap<NetId, BTreeSet<String>>,
    through_bus: HashSet<NetId>,
    bus_entries: HashSet<NetId>,
    design_wide_names: HashMap<NetId, BTreeSet<String>>,
}

/// Union-find over the nets of every sheet.
#[derive(Default)]
struct Links {
    index: HashMap<(usize, NetRoot), usize>,
    parent: Vec<usize>,
}

impl Links {
    fn node(&mut self, sheet: usize, root: NetRoot) -> usize {
        let next = self.parent.len();
        let node = *self.index.entry((sheet, root)).or_insert(next);
        if node == next {
            self.parent.push(next);
        }
        node
    }

    fn find(&mut self, mut node: usize) -> usize {
        while self.parent[node] != node {
            self.parent[node] = self.parent[self.parent[node]];
            node = self.parent[node];
        }
        node
    }

    fn union(&mut self, a: usize, b: usize) {
        let (a, b) = (self.find(a), self.find(b));
        self.parent[b] = a;
    }
}

/// A pin, where it is, and its link node.
type UnjoinedPin = (LibPin, (f64, f64), usize);

/// A sheet whose items hold their link nodes, before the sheets are joined.
struct UnjoinedSheet {
    instance: SchematicSheetInstance,
    symbol_instances: usize,
    units: Vec<(SymbolInstance, Vec<UnjoinedPin>)>,
    /// The flag marks a `(power local)` symbol.
    labels: Vec<(Label, usize, bool)>,
    sheet_pins: Vec<UnjoinedSheetPin>,
    bus_labels: Vec<Label>,
    /// Nodes that a bus entry connects to a bus.
    bus_nodes: Vec<usize>,
    /// Whether any bus of this sheet goes on to another sheet.
    bus_leaves_sheet: bool,
}

struct UnjoinedSheetPin {
    /// Instance path of the sheet it leads into.
    child: String,
    name: String,
    at: (f64, f64),
    node: usize,
}

impl DesignNets {
    /// `every_sheet_found` is false when the hierarchy names a sheet that
    /// `instances` does not hold, such as one whose file is missing.
    pub(crate) fn load(instances: &[SchematicSheetInstance], every_sheet_found: bool) -> Self {
        let mut links = Links::default();
        let mut unjoined = Vec::new();
        let mut unread = Vec::new();
        for instance in instances {
            match read_schematic(&instance.path) {
                Ok((_, tree)) => {
                    let ordinal = unjoined.len();
                    unjoined.push(read_sheet(ordinal, instance, &tree, &mut links));
                }
                Err(error) => unread.push((instance.clone(), error.into())),
            }
        }
        join_sheets(&unjoined, &mut links);

        // KiCad's precedence, then the sheet nearest the root, then the name.
        let mut best: HashMap<NetId, (u8, usize, String)> = HashMap::new();
        let mut aliases: HashMap<NetId, BTreeSet<String>> = HashMap::new();
        let mut through_bus = HashSet::new();
        let mut bus_entries = HashSet::new();
        let mut design_wide_names: HashMap<NetId, BTreeSet<String>> = HashMap::new();
        let read: HashSet<String> = unjoined
            .iter()
            .map(|sheet| sheet.instance.instance_path.clone())
            .collect();
        let mut sheets = Vec::new();
        for sheet in unjoined {
            let depth = sheet.instance.instance_path.matches('/').count();
            for (label, node, local) in &sheet.labels {
                if is_design_wide(label, *local) {
                    design_wide_names
                        .entry(NetId(links.find(*node)))
                        .or_default()
                        .insert(label.net.clone());
                }
            }
            let labels: Vec<(Label, NetId)> = sheet
                .labels
                .into_iter()
                .map(|(label, node, _)| (label, NetId(links.find(node))))
                .collect();
            for (label, net) in &labels {
                aliases.entry(*net).or_default().insert(label.net.clone());
                let rank = match label.kind {
                    LabelKind::GlobalLabel => 0,
                    LabelKind::PowerSymbol => 1,
                    LabelKind::NetLabel => 2,
                    LabelKind::HierarchicalLabel => 3,
                };
                let candidate = (rank, depth, label.net.clone());
                if best.get(net).is_none_or(|held| candidate < *held) {
                    best.insert(*net, candidate);
                }
            }
            for node in sheet.bus_nodes {
                let net = NetId(links.find(node));
                bus_entries.insert(net);
                if sheet.bus_leaves_sheet {
                    through_bus.insert(net);
                }
            }
            sheets.push(DesignSheet {
                instance: sheet.instance,
                symbol_instances: sheet.symbol_instances,
                units: sheet
                    .units
                    .into_iter()
                    .map(|(instance, pins)| DesignUnit {
                        instance,
                        pins: pins
                            .into_iter()
                            .map(|(pin, at, node)| DesignPin {
                                pin,
                                at,
                                net: NetId(links.find(node)),
                            })
                            .collect(),
                    })
                    .collect(),
                labels,
                sheet_pins: sheet
                    .sheet_pins
                    .into_iter()
                    .map(|pin| DesignSheetPin {
                        at: pin.at,
                        net: NetId(links.find(pin.node)),
                        followed: read.contains(&pin.child),
                    })
                    .collect(),
                bus_labels: sheet.bus_labels,
            });
        }
        DesignNets {
            sheets,
            complete: every_sheet_found && unread.is_empty(),
            unread,
            names: best
                .into_iter()
                .map(|(net, (_, _, name))| (net, name))
                .collect(),
            aliases,
            through_bus,
            bus_entries,
            design_wide_names,
        }
    }

    /// One file, read as a design of its own.
    pub(crate) fn load_file(path: &Path) -> anyhow::Result<Self> {
        let file = SchematicSheetInstance {
            path: path.to_path_buf(),
            instance_path: "/".to_string(),
        };
        let mut design = Self::load(&[file], true);
        match design.unread.pop() {
            Some((_, error)) => Err(error),
            None => Ok(design),
        }
    }

    /// The label text that names the net, without the sheet path KiCad puts in
    /// front of a local name. `None` when nothing names it.
    pub(crate) fn name(&self, net: NetId) -> Option<&str> {
        self.names.get(&net).map(String::as_str)
    }

    /// Every name on the net, on any sheet.
    ///
    /// [`name`](Self::name) answers what the net is *called*; this answers what
    /// it is *known as*, which is the question a classifier asks. A rail whose
    /// winning name is the global label `SYS` is still the `+3V3` rail.
    pub(crate) fn aliases(&self, net: NetId) -> impl Iterator<Item = &str> {
        self.aliases
            .get(&net)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }

    /// Whether the net enters a bus that its sheet passes on to another sheet,
    /// where this type does not follow it.
    pub(crate) fn continues_through_bus(&self, net: NetId) -> bool {
        self.through_bus.contains(&net)
    }

    /// Whether a bus entry connects the net to a bus on any sheet.
    pub(crate) fn enters_a_bus(&self, net: NetId) -> bool {
        self.bus_entries.contains(&net)
    }

    /// The names that global labels and global power symbols give each net that
    /// has one. Unlike a sheet pin's name against the label inside, two of these
    /// on one net are two nets joined.
    pub(crate) fn design_wide_names(&self) -> impl Iterator<Item = (NetId, &BTreeSet<String>)> {
        self.design_wide_names
            .iter()
            .map(|(net, names)| (*net, names))
    }
}

fn read_sheet(
    ordinal: usize,
    instance: &SchematicSheetInstance,
    tree: &SexpNode,
    links: &mut Links,
) -> UnjoinedSheet {
    let wires = extract_wires(tree);
    let buses = extract_buses(tree);
    let labels = extract_all_net_labels(tree);
    let mut graph = net_graph_for(tree, &wires, &labels);
    let mut node = |x: f64, y: f64| links.node(ordinal, graph.root_at(x, y));

    let on_bus = |x: f64, y: f64| {
        buses
            .iter()
            .any(|bus: &Wire| point_on_segment(x, y, bus.x1, bus.y1, bus.x2, bus.y2, 0.01))
    };
    let named_sheet_pins = sheet_pins(tree);
    let bus_leaves_sheet = labels.iter().any(|label| {
        matches!(
            label.kind,
            LabelKind::GlobalLabel | LabelKind::HierarchicalLabel
        ) && on_bus(label.x, label.y)
    }) || named_sheet_pins.iter().any(|(_, _, (x, y))| on_bus(*x, *y));
    let bus_nodes = bus_entry_wire_points(tree, &buses)
        .into_iter()
        .map(|(x, y)| node(x, y))
        .collect();
    let on_wire = |x: f64, y: f64| {
        wires
            .iter()
            .any(|wire| point_on_segment(x, y, wire.x1, wire.y1, wire.x2, wire.y2, 0.01))
    };
    let bus_labels = labels
        .iter()
        .filter(|label| on_bus(label.x, label.y) && !on_wire(label.x, label.y))
        .cloned()
        .collect();

    let local_power = local_power_symbols(tree);
    UnjoinedSheet {
        instance: instance.clone(),
        symbol_instances: extract_symbol_instances(tree).len(),
        units: placed_pins_by_reference(tree)
            .into_iter()
            .map(|(instance, pins)| {
                let pins = pins
                    .into_iter()
                    .map(|(pin, transform)| {
                        let (x, y) = pin_endpoint(&pin, transform);
                        (pin, (x, y), node(x, y))
                    })
                    .collect();
                (instance, pins)
            })
            .collect(),
        sheet_pins: named_sheet_pins
            .into_iter()
            .map(|(sheet, name, (x, y))| UnjoinedSheetPin {
                child: format!("{}{sheet}/", instance.instance_path),
                name,
                at: (x, y),
                node: node(x, y),
            })
            .collect(),
        labels: labels
            .into_iter()
            .map(|label| {
                let at = node(label.x, label.y);
                let local = label.kind == LabelKind::PowerSymbol
                    && label
                        .uuid
                        .as_ref()
                        .is_some_and(|uuid| local_power.contains(uuid));
                (label, at, local)
            })
            .collect(),
        bus_labels,
        bus_nodes,
        bus_leaves_sheet,
    }
}

fn join_sheets(sheets: &[UnjoinedSheet], links: &mut Links) {
    let mut design_wide: HashMap<&str, usize> = HashMap::new();
    for (label, node, local) in sheets.iter().flat_map(|sheet| &sheet.labels) {
        if is_design_wide(label, *local) {
            let anchor = *design_wide.entry(&label.net).or_insert(*node);
            links.union(anchor, *node);
        }
    }

    let by_instance: HashMap<&str, &UnjoinedSheet> = sheets
        .iter()
        .map(|sheet| (sheet.instance.instance_path.as_str(), sheet))
        .collect();
    for parent in sheets {
        for pin in &parent.sheet_pins {
            let Some(child) = by_instance.get(pin.child.as_str()) else {
                continue;
            };
            for (label, node, _) in &child.labels {
                if label.kind == LabelKind::HierarchicalLabel && label.net == pin.name {
                    links.union(pin.node, *node);
                }
            }
        }
    }
}

/// Whether a label names its net on every sheet. `local` marks a
/// `(power local)` symbol.
fn is_design_wide(label: &Label, local: bool) -> bool {
    match label.kind {
        LabelKind::GlobalLabel => true,
        LabelKind::PowerSymbol => !local,
        LabelKind::NetLabel | LabelKind::HierarchicalLabel => false,
    }
}

/// Every sheet pin, as its sheet symbol's UUID, its name and its position.
fn sheet_pins(tree: &SexpNode) -> Vec<(String, String, (f64, f64))> {
    let text = |node: Option<&SexpNode>| node?.get(1)?.as_str().map(str::to_string);
    tree.find_all("sheet")
        .into_iter()
        .filter_map(|sheet| Some((text(sheet.find("uuid"))?, sheet)))
        .flat_map(|(uuid, sheet)| {
            sheet
                .find_all("pin")
                .into_iter()
                .filter_map(move |pin| {
                    let at = pin.find("at")?;
                    Some((
                        uuid.clone(),
                        text(Some(pin))?,
                        (at.get_f64(1)?, at.get_f64(2)?),
                    ))
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// UUIDs of the placed power symbols KiCad keeps local to their sheet.
fn local_power_symbols(tree: &SexpNode) -> HashSet<String> {
    let library = tree
        .find("lib_symbols")
        .map(|node| node.find_all("symbol"))
        .unwrap_or_default();
    extract_symbol_instances(tree)
        .into_iter()
        .filter(|instance| {
            find_lib_symbol(&library, instance)
                .and_then(|symbol| symbol.find("power")?.get(1)?.as_str())
                == Some("local")
        })
        .filter_map(|instance| instance.uuid)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The committed KiCad 10.0.8 project; its README has KiCad's own netlist.
    fn fixture_design(edit_sensor: impl Fn(String) -> String) -> DesignNets {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hierarchy_nets");
        let tmp = tempfile::tempdir().unwrap();
        let mut root_uuids = HashMap::new();
        for file in ["hierarchy_nets", "supply", "sensor", "digital"] {
            let file = format!("{file}.kicad_sch");
            let mut text = std::fs::read_to_string(source.join(&file)).unwrap();
            if file == "sensor.kicad_sch" {
                text = edit_sensor(text);
            }
            std::fs::write(tmp.path().join(file), text).unwrap();
        }
        let root = tmp.path().join("hierarchy_nets.kicad_sch");
        let (_, tree) = read_schematic(&root).unwrap();
        for sheet in tree.find_all("sheet") {
            let name = sheet.find_all("property")[0]
                .get(2)
                .unwrap()
                .as_str()
                .unwrap();
            let uuid = sheet
                .find("uuid")
                .unwrap()
                .get(1)
                .unwrap()
                .as_str()
                .unwrap();
            root_uuids.insert(name.to_string(), uuid.to_string());
        }
        let mut instances = vec![SchematicSheetInstance {
            path: root,
            instance_path: "/".into(),
        }];
        for (name, file) in [
            ("Supply", "supply"),
            ("SensorA", "sensor"),
            ("SensorB", "sensor"),
            ("Digital", "digital"),
        ] {
            instances.push(SchematicSheetInstance {
                path: tmp.path().join(format!("{file}.kicad_sch")),
                instance_path: format!("/{}/", root_uuids[name]),
            });
        }
        DesignNets::load(&instances, true)
    }

    /// The component pins on the net of `reference`'s `pin` on `sheet`, each
    /// with the ordinal of its sheet. Power symbols are left out, as KiCad's
    /// netlist leaves them out.
    fn pins_with(design: &DesignNets, sheet: usize, reference: &str, pin: &str) -> Vec<String> {
        let all = || {
            design
                .sheets
                .iter()
                .enumerate()
                .flat_map(|(ordinal, held)| {
                    held.units.iter().flat_map(move |unit| {
                        unit.pins
                            .iter()
                            .map(move |held| (ordinal, &unit.instance.reference, held))
                    })
                })
        };
        let (.., wanted) = all()
            .find(|(ordinal, held, pin_held)| {
                *ordinal == sheet && *held == reference && pin_held.pin.number == pin
            })
            .unwrap();
        let mut pins: Vec<String> = all()
            .filter(|(_, reference, held)| held.net == wanted.net && !reference.starts_with('#'))
            .map(|(ordinal, reference, held)| format!("{ordinal}:{reference}.{}", held.pin.number))
            .collect();
        pins.sort();
        pins
    }

    /// Expected pins are KiCad's netlist. Sheets 2 and 3 are one file, so both
    /// read the reference that file stores; KiCad annotates sheet 3 separately.
    #[test]
    fn nets_join_across_sheets_as_kicads_netlist_joins_them() {
        let design = fixture_design(|text| text);
        // A sheet pin into three sheets, two of them the same file.
        assert_eq!(
            pins_with(&design, 2, "U1", "8"),
            ["1:C3.1", "2:C4.1", "2:U1.8", "3:C4.1", "3:U1.8"]
        );
        // A global power symbol.
        assert_eq!(
            pins_with(&design, 1, "C1", "1"),
            [
                "0:R1.1", "0:R2.1", "0:R4.1", "0:R5.1", "1:C1.1", "1:C2.1", "1:TP1.1", "2:R6.1",
                "3:R6.1", "4:U3.1", "4:U4.8"
            ]
        );
        // A global label.
        assert_eq!(pins_with(&design, 0, "R4", "2"), ["0:R4.2", "4:U3.6"]);
        // A local label on a sheet used twice is two nets.
        assert_eq!(pins_with(&design, 2, "U1", "1"), ["2:R6.2", "2:U1.1"]);
        // A bus is not followed, and says so on both sides of the boundary.
        let net = |sheet: usize, reference: &str, number: &str| {
            design.sheets[sheet]
                .units
                .iter()
                .find(|unit| unit.instance.reference == reference)
                .and_then(|unit| unit.pins.iter().find(|held| held.pin.number == number))
                .unwrap()
                .net
        };
        assert!(design.continues_through_bus(net(0, "R1", "2")));
        assert!(design.continues_through_bus(net(4, "U3", "3")));
        assert!(!design.continues_through_bus(net(0, "R4", "2")));
    }

    /// KiCad 10.0.8 gives each use of the sheet its own `+3V3` once the symbol
    /// is `(power local)`: `/SensorA/+3V3` is R6.1 alone.
    #[test]
    fn a_local_power_symbol_stays_on_its_sheet() {
        let design = fixture_design(|text| {
            let symbol = text.find("(symbol \"power:+3V3\"").unwrap();
            let (before, after) = text.split_at(symbol);
            format!(
                "{before}{}",
                after.replacen("(power global)", "(power local)", 1)
            )
        });
        assert_eq!(pins_with(&design, 2, "R6", "1"), ["2:R6.1"]);
    }
}
