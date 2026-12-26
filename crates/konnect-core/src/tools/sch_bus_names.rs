//! What a bus name stands for.
//!
//! KiCad connects a bus by the names of its members, with or without a drawn
//! bus: `D[0..3]` is `D0` to `D3`, `I2C1{SDA SCL}` is `I2C1.SDA` and
//! `I2C1.SCL`, and a group may name an alias kept in the project file. The rules
//! here, including what is *not* a bus, were read off KiCad 10.0.8's netlists.

use konnect_sexp::SexpNode;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// The project's bus aliases: a name, and the members it stands for.
pub(crate) type BusAliases = HashMap<String, Vec<String>>;

/// One net of a bus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BusMember {
    /// The net's full name: `D2`, `I2C1.SDA`.
    pub(crate) name: String,
    /// The name inside the group, `SDA`, or the full name in a vector.
    local: String,
    /// The position in a plain vector, counted from its lowest number.
    index: Option<usize>,
}

impl BusMember {
    /// The member of `others` this one is when two buses are joined. Vectors
    /// pair by position, whatever their names and numbers; anything with a
    /// group in it pairs by the name inside the group.
    pub(crate) fn counterpart<'a, T>(
        &self,
        others: &'a [(BusMember, T)],
    ) -> Option<&'a (BusMember, T)> {
        others.iter().find(|(other, _)| {
            if self.index.is_some() && other.index.is_some() {
                self.index == other.index
            } else {
                self.local == other.local
            }
        })
    }
}

/// The members of `name`, or `None` when it is the name of a single net.
pub(crate) fn bus_members(name: &str, aliases: &BusAliases) -> Option<Vec<BusMember>> {
    if let Some(names) = vector_names(name) {
        return Some(
            names
                .into_iter()
                .enumerate()
                .map(|(index, name)| BusMember {
                    local: name.clone(),
                    name,
                    index: Some(index),
                })
                .collect(),
        );
    }

    let (prefix, members) = group_parts(name)?;
    let mut locals = Vec::new();
    for member in members {
        // One level: an alias named inside an alias is an ordinary net.
        let expanded = aliases
            .get(member)
            .map(|held| held.iter().map(String::as_str).collect())
            .unwrap_or_else(|| vec![member]);
        for member in expanded {
            locals.extend(vector_names(member).unwrap_or_else(|| vec![member.to_string()]));
        }
    }
    Some(
        locals
            .into_iter()
            .map(|local| BusMember {
                name: if prefix.is_empty() {
                    local.clone()
                } else {
                    format!("{prefix}.{local}")
                },
                local,
                index: None,
            })
            .collect(),
    )
}

/// `D[0..3]`, `~{CS[0..1]}`, `D[0..1]P`. One number, as in `D[3]` or
/// `D[2..2]`, is not a bus.
fn vector_names(name: &str) -> Option<Vec<String>> {
    /// More lines than any connector has; a longer range is a typing mistake
    /// that would otherwise be expanded in full.
    const MAX_WIDTH: u32 = 4096;

    let (prefix, rest) = name.split_once('[')?;
    let (range, suffix) = rest.split_once(']')?;
    if prefix.contains(char::is_whitespace) || has_plain_brace(prefix) {
        return None;
    }
    if !suffix.chars().all(|c| "+-PN}".contains(c)) {
        return None;
    }
    let (from, to) = range.split_once("..")?;
    let digits = |text: &str| {
        (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse::<u32>().ok())
            .flatten()
    };
    let (from, to) = (digits(from)?, digits(to)?);
    let (low, high) = (from.min(to), from.max(to));
    if low == high || high - low >= MAX_WIDTH {
        return None;
    }
    Some(
        (low..=high)
            .map(|number| format!("{prefix}{number}{suffix}"))
            .collect(),
    )
}

/// `I2C1{SDA SCL}` as its prefix and members.
fn group_parts(name: &str) -> Option<(&str, Vec<&str>)> {
    let open = plain_brace(name)?;
    let prefix = &name[..open];
    let members = name[open + 1..].strip_suffix('}')?;
    // A group inside a group is not a bus to KiCad, and `{slash}` is how it
    // stores the character `/` in an ordinary name.
    if prefix.contains(char::is_whitespace) || has_plain_brace(members) || is_escape(members) {
        return None;
    }
    let mut depth = 0i32;
    for c in members.chars() {
        depth += i32::from(c == '{') - i32::from(c == '}');
        if depth < 0 {
            return None;
        }
    }
    let members: Vec<&str> = members
        .split([' ', ','])
        .filter(|member| !member.is_empty())
        .collect();
    (!members.is_empty()).then_some((prefix, members))
}

/// The first `{` that opens no text formatting: `~{…}`, `_{…}` or `^{…}`.
fn plain_brace(text: &str) -> Option<usize> {
    text.char_indices()
        .find(|(at, c)| *c == '{' && !text[..*at].ends_with(['~', '_', '^']))
        .map(|(at, _)| at)
}

fn has_plain_brace(text: &str) -> bool {
    plain_brace(text).is_some()
}

fn is_escape(token: &str) -> bool {
    [
        "slash",
        "backslash",
        "lt",
        "gt",
        "colon",
        "dblquote",
        "return",
        "tab",
        "brace",
        "space",
        "bar",
    ]
    .contains(&token)
}

/// The aliases a sheet file holds itself, as KiCad 9 and older saved them. KiCad
/// 10 still applies them to the whole design.
pub(crate) fn sheet_aliases(tree: &SexpNode) -> BusAliases {
    let texts = |node: &SexpNode| -> Vec<String> {
        (1..)
            .map_while(|at| node.get(at))
            .filter_map(|item| item.as_str().map(str::to_string))
            .collect()
    };
    tree.find_all("bus_alias")
        .into_iter()
        .filter_map(|alias| {
            Some((
                alias.get(1)?.as_str()?.to_string(),
                texts(alias.find("members")?),
            ))
        })
        .collect()
}

/// The aliases in the project file `schematic` belongs to: the one of the same
/// name, or else the only one in the nearest folder above that has any, since a
/// sheet may be checked on its own. No readable project file means no aliases.
pub(crate) fn project_aliases(schematic: &Path) -> BusAliases {
    let own = schematic.with_extension("kicad_pro");
    let project = if own.is_file() {
        Some(own)
    } else {
        schematic
            .ancestors()
            .skip(1)
            .map(projects_in)
            .find(|projects| !projects.is_empty())
            .filter(|projects| projects.len() == 1)
            .and_then(|mut projects| projects.pop())
    };
    project
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|project| {
            serde_json::from_value(project.pointer("/schematic/bus_aliases")?.clone()).ok()
        })
        .unwrap_or_default()
}

fn projects_in(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .filter_map(|entry| Some(entry.ok()?.path()))
        .filter(|path| path.extension().is_some_and(|held| held == "kicad_pro"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(name: &str) -> Option<Vec<String>> {
        let aliases = BusAliases::from([
            (
                "AL".into(),
                vec!["SDA".into(), "Q[0..1]".into(), "BL".into()],
            ),
            ("BL".into(), vec!["CC".into()]),
        ]);
        bus_members(name, &aliases)
            .map(|members| members.into_iter().map(|member| member.name).collect())
    }

    /// Each row was netlisted by KiCad 10.0.8, with these labels on pins of two
    /// sheets and the name on a sheet pin between them.
    #[test]
    fn bus_names_expand_as_kicad_expands_them() {
        for (name, expected) in [
            ("D[0..1]", &["D0", "D1"][..]),
            ("D[1..0]", &["D0", "D1"]),
            ("D[00..01]", &["D0", "D1"]),
            ("D[0..1]P", &["D0P", "D1P"]),
            ("D[0..1]+", &["D0+", "D1+"]),
            ("~{CS[0..1]}", &["~{CS0}", "~{CS1}"]),
            ("~{CS}[0..1]", &["~{CS}0", "~{CS}1"]),
            ("I2C1{SDA SCL}", &["I2C1.SDA", "I2C1.SCL"]),
            ("{AA BB}", &["AA", "BB"]),
            ("{A,B}", &["A", "B"]),
            ("G{ A }", &["G.A"]),
            ("~{G}{A B}", &["~{G}.A", "~{G}.B"]),
            ("N{D[0..1] CK ~{CS}}", &["N.D0", "N.D1", "N.CK", "N.~{CS}"]),
            ("P{AL Z}", &["P.SDA", "P.Q0", "P.Q1", "P.BL", "P.Z"]),
        ] {
            assert_eq!(
                names(name).as_deref(),
                Some(&expected.iter().map(|n| n.to_string()).collect::<Vec<_>>()[..]),
                "{name}"
            );
        }
    }

    #[test]
    fn single_nets_are_not_buses() {
        for name in [
            "D0",
            "D[3]",
            "E[2..2]",
            "D[0.1]",
            "D[0..1]_P",
            "~{RESET}",
            "A{slash}",
            "A{slash}B",
            "A{slash}B[0..1]",
            "G{A H{B C}}",
            "D[0..99999999]",
            "G{}",
            "[",
            "{",
            "}",
        ] {
            assert_eq!(names(name), None, "{name}");
        }
    }

    #[test]
    fn aliases_come_from_the_project_and_from_older_sheets() {
        let tmp = tempfile::tempdir().unwrap();
        let sheets = tmp.path().join("sheets");
        std::fs::create_dir(&sheets).unwrap();
        std::fs::write(
            tmp.path().join("p.kicad_pro"),
            r#"{"schematic": {"bus_aliases": {"AL": ["SDA", "SCL"]}}}"#,
        )
        .unwrap();
        let expected = BusAliases::from([("AL".into(), vec!["SDA".into(), "SCL".into()])]);
        assert_eq!(project_aliases(&tmp.path().join("p.kicad_sch")), expected);
        assert_eq!(project_aliases(&sheets.join("child.kicad_sch")), expected);

        let sheet = r#"(kicad_sch (bus_alias "AL" (members "SDA" "SCL")))"#;
        let path = tmp.path().join("old.kicad_sch");
        std::fs::write(&path, sheet).unwrap();
        let (_, tree) = konnect_sexp::schematic::read_schematic(&path).unwrap();
        assert_eq!(sheet_aliases(&tree), expected);
    }
}
