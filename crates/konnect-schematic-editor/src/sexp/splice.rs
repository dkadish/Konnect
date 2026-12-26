//! Write an edited model back into the text it was loaded from.
//!
//! Serialising the whole model reformats every item in the file: line endings,
//! item order, attribute order, anything the typed model does not carry. This
//! module instead compares the model as loaded (`base`) with the model as
//! edited (`target`) and touches only the source text of the nodes that
//! differ. Everything else keeps the bytes KiCad wrote.
//!
//! The comparison is model against model, never model against text, so a
//! token the model drops or normalises is not mistaken for an edit.

use std::collections::HashMap;

use super::parser::{parse_with_spans, Span};
use super::{writer, SexpNode};

/// Identifies a node among its siblings: tag, identity, and occurrence number
/// among siblings sharing both.
type Key<'a> = (&'a str, &'a str, usize);

/// Apply the difference between `base` and `target` to `source`, the text
/// `base` was read from. `None` when `source` does not parse.
///
/// Sibling order is taken from `source`: a reordering in `target` alone is not
/// applied. Callers must check that the result reads back as `target`.
pub fn splice(source: &str, base: &SexpNode, target: &SexpNode, indent: &str) -> Option<String> {
    let (node, span) = parse_with_spans(source).ok()?;
    let mut splicer = Splicer {
        source,
        indent,
        edits: Vec::new(),
    };
    splicer.merge(&node, &span, base, target, 0);
    Some(splicer.apply())
}

struct Splicer<'a> {
    source: &'a str,
    indent: &'a str,
    /// Non-overlapping `(start, end, replacement)`, byte offsets in `source`.
    edits: Vec<(usize, usize, String)>,
}

impl Splicer<'_> {
    fn merge(
        &mut self,
        node: &SexpNode,
        span: &Span,
        base: &SexpNode,
        target: &SexpNode,
        depth: usize,
    ) {
        if base == target {
            return;
        }
        if !can_merge(node, base, target) {
            let text = writer::write_at_depth(target, depth, self.indent);
            self.edits.push((span.start, span.end, text));
            return;
        }

        // Where the next new child goes: after the source text of the sibling
        // that precedes it in `target`, or after the leading scalars.
        let mut anchor = span.start + 1;
        let scalars = |n: &SexpNode| -> Vec<SexpNode> {
            n.children()
                .iter()
                .filter(|c| !c.is_list())
                .cloned()
                .collect()
        };
        let scalar_spans = node
            .children()
            .iter()
            .zip(&span.children)
            .filter(|(child, _)| !child.is_list());
        for (((_, at), old), new) in scalar_spans.zip(scalars(base)).zip(scalars(target)) {
            if old != new {
                let text = writer::write_at_depth(&new, depth + 1, self.indent);
                self.edits.push((at.start, at.end, text));
            }
            anchor = at.end;
        }

        let in_source: HashMap<Key, usize> = keyed(node).into_iter().collect();
        let in_base: HashMap<Key, usize> = keyed(base).into_iter().collect();
        let in_target = keyed(target);

        for (key, index) in &in_target {
            let wanted = &target.children()[*index];
            let loaded = in_base.get(key).map(|i| &base.children()[*i]);
            let written = in_source.get(key).filter(|_| loaded.is_some());
            match (loaded, written) {
                (Some(loaded), Some(&i)) => {
                    let at = &span.children[i];
                    self.merge(&node.children()[i], at, loaded, wanted, depth + 1);
                    anchor = at.end;
                }
                // The model supplies a default the file leaves out, and it is
                // still the default: leave it out.
                (Some(loaded), None) if loaded == wanted => {}
                _ => {
                    let text = format!(
                        "\n{}{}",
                        self.indent.repeat(depth + 1),
                        writer::write_at_depth(wanted, depth + 1, self.indent)
                    );
                    self.edits.push((anchor, anchor, text));
                }
            }
        }

        let kept: std::collections::HashSet<Key> = in_target.iter().map(|(key, _)| *key).collect();
        for key in in_base.keys().filter(|key| !kept.contains(*key)) {
            if let Some(&i) = in_source.get(key) {
                let at = &span.children[i];
                self.edits
                    .push((self.leading_whitespace(at.start), at.end, String::new()));
            }
        }
    }

    /// Start of the indentation before `start`, including its line break.
    fn leading_whitespace(&self, start: usize) -> usize {
        let before = self.source[..start].trim_end_matches([' ', '\t']);
        let before = before
            .strip_suffix('\n')
            .map_or(before, |line| line.strip_suffix('\r').unwrap_or(line));
        before.len()
    }

    fn apply(mut self) -> String {
        // Stable, so insertions sharing an anchor keep their order; and an
        // insertion precedes a deletion that starts at the same offset.
        self.edits.sort_by_key(|(start, end, _)| (*start, *end));
        let mut out = String::with_capacity(self.source.len() + 1024);
        let mut at = 0;
        for (start, end, text) in &self.edits {
            out.push_str(&self.source[at..*start]);
            out.push_str(&konnect_sexp::writer::with_line_endings_of(
                self.source,
                text,
            ));
            at = *end;
        }
        out.push_str(&self.source[at..]);
        out
    }
}

/// Whether `node` can be edited child by child. Otherwise it is replaced
/// whole: a scalar, a different number of scalars, or a node such as
/// `(lib_symbols)` that is gaining its first list child and needs relaying out.
fn can_merge(node: &SexpNode, base: &SexpNode, target: &SexpNode) -> bool {
    let shape = |n: &SexpNode| n.children().iter().filter(|c| !c.is_list()).count();
    let has_list = |n: &SexpNode| n.children().iter().any(SexpNode::is_list);
    node.is_list()
        && base.is_list()
        && target.is_list()
        && shape(node) == shape(base)
        && shape(base) == shape(target)
        && (has_list(node) || !has_list(target))
}

/// The list children of `node` with their indices, each under a unique key.
fn keyed(node: &SexpNode) -> Vec<(Key<'_>, usize)> {
    let mut seen: HashMap<(&str, &str), usize> = HashMap::new();
    node.children()
        .iter()
        .enumerate()
        .filter(|(_, child)| child.is_list())
        .map(|(index, child)| {
            let tag = child.tag().unwrap_or("");
            let identity = identity(child);
            let count = seen.entry((tag, identity)).or_default();
            let key = (tag, identity, *count);
            *count += 1;
            (key, index)
        })
        .collect()
}

/// What names a node to a reader: its UUID, else the quoted name of a node
/// that has one (`(property "Value" …)`, `(property private "Note" …)`, `(symbol "Device:R" …)`,
/// `(path "/…" …)`). A plain `(reference "R1")` has only a value.
fn identity(node: &SexpNode) -> &str {
    if let Some(uuid) = node.get_value("uuid").filter(|uuid| !uuid.is_empty()) {
        return uuid;
    }
    if node.tag() == Some("property") || node.args().iter().any(SexpNode::is_list) {
        match node.args() {
            [SexpNode::Str(name), ..] => return name,
            [SexpNode::Atom(mark), SexpNode::Str(name), ..] if mark == "private" => return name,
            _ => {}
        }
    }
    ""
}
