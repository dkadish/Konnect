//! Nets across the sheets of a schematic hierarchy.
//!
//! [`NetGraph`](super::sch_connectivity::NetGraph) answers for one sheet. A
//! rail is usually drawn on many, so asking each sheet alone whether "its" rail
//! has a capacitor accuses every sheet that only passes the rail through.
//! [`DesignNets`] joins the per-sheet graphs the way KiCad does:
//!
//! - a global label, or a global power symbol, joins its name on every sheet;
//! - a sheet pin joins the hierarchical label of that name inside its sheet;
//! - a bus joins its members by name, drawn or not. A sheet with the label
//!   `D[0..3]` puts its net `D0` on that bus, and the sheet pin `D[0..3]` takes it
//!   to the parent.
//!
//! Local labels and `(power local)` symbols stay on their own sheet instance.
//!
//! A member of a bus that goes to a sheet this design does not hold is marked by
//! [`DesignNets::continues_through_bus`], so a caller that found nothing on it can
//! say that it did not look everywhere.
//!
//! One sheet is a design of one, so file-scoped callers use the same type.

use crate::tools::placed_pins_by_reference;
use crate::tools::sch_bus_names::{
    bus_members, project_aliases, sheet_aliases, BusAliases, BusMember,
};
use crate::tools::sch_connectivity::{net_graph_for, NetRoot};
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

impl DesignSheet {
    pub(crate) fn names_a_bus(&self, label: &Label) -> bool {
        self.bus_labels
            .iter()
            .any(|bus| bus.net == label.net && (bus.x, bus.y) == (label.x, label.y))
    }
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
    design_wide_names: HashMap<NetId, BTreeSet<String>>,
}

/// Union-find over the nets of every sheet.
#[derive(Default)]
struct Links {
    index: HashMap<(usize, NetRoot), usize>,
    /// Bus members by sheet and name. A bus can pass a member through a sheet
    /// where no label names it, so it needs a node of its own.
    members: HashMap<(usize, String), usize>,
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

    /// A net that nothing on its sheet names.
    fn unnamed(&mut self) -> usize {
        let node = self.parent.len();
        self.parent.push(node);
        node
    }

    fn has_member(&self, sheet: usize, name: &str) -> bool {
        self.members.contains_key(&(sheet, name.to_string()))
    }

    /// The net called `name` on one sheet, which `labels` are the labels of.
    fn member(&mut self, sheet: usize, name: &str, labels: &[(Label, usize, bool)]) -> usize {
        if let Some(node) = self.members.get(&(sheet, name.to_string())) {
            return *node;
        }
        let node = self.unnamed();
        self.members.insert((sheet, name.to_string()), node);
        for (_, held, _) in labels.iter().filter(|(label, ..)| label.net == name) {
            self.union(node, *held);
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
    buses: Vec<SheetBus>,
}

/// One bus of a sheet: what is joined by bus lines, by sharing a point or by
/// sharing a name.
#[derive(Default)]
struct SheetBus {
    labels: Vec<(LabelKind, String)>,
    /// Bus-named sheet pins: the instance path each leads into, and its name.
    pins: Vec<(String, String)>,
}

impl SheetBus {
    /// The names whose members are nets of this sheet, KiCad's choice of name
    /// first. Every label counts, but a sheet pin only names a bus that has no
    /// label, and then only one pin does.
    fn names(&self) -> Vec<&str> {
        let mut labels: Vec<(u8, &str)> = self
            .labels
            .iter()
            .map(|(kind, name)| (label_rank(*kind), name.as_str()))
            .collect();
        labels.sort();
        labels.dedup();
        if labels.is_empty() {
            return self
                .pins
                .iter()
                .map(|(_, name)| name.as_str())
                .min()
                .into_iter()
                .collect();
        }
        labels.into_iter().map(|(_, name)| name).collect()
    }

    fn has_hierarchical_label(&self, name: &str) -> bool {
        self.labels
            .iter()
            .any(|(kind, held)| *kind == LabelKind::HierarchicalLabel && held == name)
    }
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
        let mut trees = Vec::new();
        let mut unread = Vec::new();
        let mut aliases = instances
            .first()
            .map(|root| project_aliases(&root.path))
            .unwrap_or_default();
        for instance in instances {
            match read_schematic(&instance.path) {
                Ok((_, tree)) => {
                    aliases.extend(sheet_aliases(&tree));
                    trees.push((instance, tree));
                }
                Err(error) => unread.push((instance.clone(), error.into())),
            }
        }
        let mut links = Links::default();
        let unjoined: Vec<UnjoinedSheet> = trees
            .iter()
            .enumerate()
            .map(|(ordinal, (instance, tree))| {
                read_sheet(ordinal, instance, tree, &aliases, &mut links)
            })
            .collect();
        join_sheets(&unjoined, &mut links);
        let through_bus = join_buses(&unjoined, &aliases, &mut links);

        // KiCad's precedence, then the sheet nearest the root, then the name.
        let mut best: HashMap<NetId, (u8, usize, String)> = HashMap::new();
        let mut aliases: HashMap<NetId, BTreeSet<String>> = HashMap::new();
        let through_bus = through_bus
            .into_iter()
            .map(|node| NetId(links.find(node)))
            .collect();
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
                let candidate = (label_rank(label.kind), depth, label.net.clone());
                if best.get(net).is_none_or(|held| candidate < *held) {
                    best.insert(*net, candidate);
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

    /// Whether the net is a member of a bus that goes to a sheet this design does
    /// not hold.
    pub(crate) fn continues_through_bus(&self, net: NetId) -> bool {
        self.through_bus.contains(&net)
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
    aliases: &BusAliases,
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
    let on_wire = |x: f64, y: f64| {
        wires
            .iter()
            .any(|wire| point_on_segment(x, y, wire.x1, wire.y1, wire.x2, wire.y2, 0.01))
    };
    let is_bus = |name: &str| bus_members(name, aliases).is_some();
    let bus_labels: Vec<Label> = labels
        .iter()
        .filter(|label| {
            is_bus(&label.net) || (on_bus(label.x, label.y) && !on_wire(label.x, label.y))
        })
        .cloned()
        .collect();
    let bus_names: Vec<Label> = bus_labels
        .iter()
        .filter(|label| label.kind != LabelKind::PowerSymbol && is_bus(&label.net))
        .cloned()
        .collect();
    // The same graph as for wires: bus lines join at their ends and at junction
    // dots, and two labels of one name are one bus.
    let mut bus_graph = net_graph_for(tree, &buses, &bus_names);
    let mut buses: Vec<(NetRoot, SheetBus)> = Vec::new();
    let mut bus_at = |x: f64, y: f64, add: &mut dyn FnMut(&mut SheetBus)| {
        let root = bus_graph.root_at(x, y);
        let at = buses
            .iter()
            .position(|(held, _)| *held == root)
            .unwrap_or_else(|| {
                buses.push((root, SheetBus::default()));
                buses.len() - 1
            });
        add(&mut buses[at].1);
    };
    for label in &bus_names {
        bus_at(label.x, label.y, &mut |bus| {
            bus.labels.push((label.kind, label.net.clone()))
        });
    }
    for (sheet, name, (x, y)) in named_sheet_pins.iter().filter(|(_, name, _)| is_bus(name)) {
        bus_at(*x, *y, &mut |bus| {
            bus.pins
                .push((format!("{}{sheet}/", instance.instance_path), name.clone()))
        });
    }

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
        buses: buses.into_iter().map(|(_, bus)| bus).collect(),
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

/// Join the members of every bus, on each sheet and across sheet pins, and
/// return the nodes of the members that go on to a sheet nobody read.
fn join_buses(sheets: &[UnjoinedSheet], aliases: &BusAliases, links: &mut Links) -> Vec<usize> {
    let ordinals: HashMap<&str, usize> = sheets
        .iter()
        .enumerate()
        .map(|(ordinal, sheet)| (sheet.instance.instance_path.as_str(), ordinal))
        .collect();
    let mut design_wide: HashMap<String, usize> = HashMap::new();
    for (label, node, local) in sheets.iter().flat_map(|sheet| &sheet.labels) {
        if is_design_wide(label, *local) {
            design_wide.entry(label.net.clone()).or_insert(*node);
        }
    }

    // On each sheet: the members of a bus's first name, with every other name
    // joined onto them. Labelled buses go first, because a sheet pin's members
    // join what the labels name but never those of another pin: two pins called
    // `D[0..1]` with nothing drawn between them are two buses.
    let mut members: Vec<Vec<Vec<(BusMember, usize)>>> = Vec::new();
    for (ordinal, sheet) in sheets.iter().enumerate() {
        let mut of_sheet = vec![Vec::new(); sheet.buses.len()];
        let (labelled, unlabelled): (Vec<usize>, Vec<usize>) =
            (0..sheet.buses.len()).partition(|bus| !sheet.buses[*bus].labels.is_empty());
        for index in labelled {
            let bus = &sheet.buses[index];
            let of_bus: &mut Vec<(BusMember, usize)> = &mut of_sheet[index];
            for (position, name) in bus.names().into_iter().enumerate() {
                let is_global = bus
                    .labels
                    .iter()
                    .any(|(kind, held)| *kind == LabelKind::GlobalLabel && held == name);
                for member in bus_members(name, aliases).unwrap_or_default() {
                    let node = links.member(ordinal, &member.name, &sheet.labels);
                    if is_global {
                        let anchor = *design_wide.entry(member.name.clone()).or_insert(node);
                        links.union(anchor, node);
                    }
                    if position == 0 {
                        of_bus.push((member, node));
                    } else if let Some((_, first)) = member.counterpart(of_bus) {
                        links.union(*first, node);
                    }
                }
            }
        }
        for index in unlabelled {
            for name in sheet.buses[index].names() {
                for member in bus_members(name, aliases).unwrap_or_default() {
                    let named = links.has_member(ordinal, &member.name)
                        || sheet
                            .labels
                            .iter()
                            .any(|(label, ..)| label.net == member.name);
                    let node = if named {
                        links.member(ordinal, &member.name, &sheet.labels)
                    } else {
                        links.unnamed()
                    };
                    of_sheet[index].push((member, node));
                }
            }
        }
        members.push(of_sheet);
    }

    let mut unfollowed = Vec::new();
    for (ordinal, sheet) in sheets.iter().enumerate() {
        let parent_is_read = parent_path(&sheet.instance.instance_path)
            .is_some_and(|parent| ordinals.contains_key(parent));
        for (bus, of_bus) in sheet.buses.iter().zip(&members[ordinal]) {
            let mut leaves = !parent_is_read
                && bus
                    .labels
                    .iter()
                    .any(|(kind, _)| *kind == LabelKind::HierarchicalLabel);
            for (child, name) in &bus.pins {
                let Some(&child) = ordinals.get(child.as_str()) else {
                    leaves = true;
                    continue;
                };
                for (_, inside) in sheets[child]
                    .buses
                    .iter()
                    .zip(&members[child])
                    .filter(|(inside, _)| inside.has_hierarchical_label(name))
                {
                    for (member, node) in inside {
                        if let Some((_, outside)) = member.counterpart(of_bus) {
                            links.union(*outside, *node);
                        }
                    }
                }
            }
            if leaves {
                unfollowed.extend(of_bus.iter().map(|(_, node)| *node));
            }
        }
    }
    unfollowed
}

/// `/a/` for `/a/b/`, and `None` for the root.
fn parent_path(instance_path: &str) -> Option<&str> {
    let inner = instance_path.strip_suffix('/')?;
    Some(&inner[..=inner.rfind('/')?])
}

/// KiCad's precedence for the name of a net, best first.
fn label_rank(kind: LabelKind) -> u8 {
    match kind {
        LabelKind::GlobalLabel => 0,
        LabelKind::PowerSymbol => 1,
        LabelKind::NetLabel => 2,
        LabelKind::HierarchicalLabel => 3,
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
        // A member of the bus `D[0..1]`, tapped on both sides of a sheet pin.
        assert_eq!(pins_with(&design, 0, "R1", "2"), ["0:R1.2", "4:U3.3"]);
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

    /// Every net of the bus fixture against KiCad 10.0.8's netlist, which its
    /// README records. Pin references are unique there.
    #[test]
    fn buses_join_by_name_as_kicads_netlist_joins_them() {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/bus_by_name");
        let root = source.join("bus_by_name.kicad_sch");
        let (_, tree) = read_schematic(&root).unwrap();
        let mut instances = vec![SchematicSheetInstance {
            path: root,
            instance_path: "/".into(),
        }];
        for sheet in tree.find_all("sheet") {
            let text = |node: &SexpNode, at| node.get(at).unwrap().as_str().unwrap().to_string();
            let file = sheet
                .find_all("property")
                .into_iter()
                .find(|property| text(property, 1) == "Sheetfile")
                .map(|property| text(property, 2))
                .unwrap();
            instances.push(SchematicSheetInstance {
                path: source.join(file),
                instance_path: format!("/{}/", text(sheet.find("uuid").unwrap(), 1)),
            });
        }
        let design = DesignNets::load(&instances, true);

        let mut nets: HashMap<NetId, Vec<&str>> = HashMap::new();
        for unit in design.sheets.iter().flat_map(|sheet| &sheet.units) {
            nets.entry(unit.pins[0].net)
                .or_default()
                .push(&unit.instance.reference);
        }
        let mut nets: Vec<String> = nets
            .into_values()
            .map(|mut pins| {
                pins.sort();
                pins.join(" ")
            })
            .collect();
        nets.sort();
        assert_eq!(
            nets,
            [
                "J11 J21",
                "J110 J29",
                "J12 J22",
                "J13 J23 J31",
                "J14 J24",
                "J15",
                "J16 J25",
                "J17 J26",
                "J18 J27",
                "J19 J28",
                "J210"
            ]
        );
    }
}
