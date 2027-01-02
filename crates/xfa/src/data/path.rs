use super::{DataNode, DataPath, Field, MAX_DEPTH, MAX_NODES, Node, SomIndices, Template, XFA_DATA_NS};

fn to_node(n: crate::xml::Node, depth: usize) -> DataNode {
    let name = n.tag_name().name().to_string();
    let children: Vec<DataNode> =
        if depth < MAX_DEPTH { n.children().filter(|c| c.is_element()).map(|c| to_node(c, depth + 1)).collect() } else { Vec::new() };
    // The text of a leaf is its value (a comment is not part of it). Preserve non-blank
    // mixed content to distinguish a structured container from a text-only pick group.
    let texts = || n.children().filter(|c| c.is_text()).filter_map(|c| c.text());
    let text = if children.is_empty() || texts().any(|t| !t.trim().is_empty()) { texts().collect::<String>() } else { String::new() };
    let group = n.attribute((XFA_DATA_NS, "dataNode")) == Some("dataGroup");
    DataNode { name, text, children, group }
}

/// The `xfa:data` element of the datasets packet in `xdp` (or a bare datasets document), as a
/// tree whose root is that element.
pub fn parse_datasets(xdp: &str) -> Option<DataNode> {
    if crate::xml_nesting_depth(xdp) > crate::MAX_XML_DEPTH {
        return None;
    }
    let opts = crate::xml::ParsingOptions { allow_dtd: false, nodes_limit: MAX_NODES };
    let doc = crate::xml::Document::parse_with_options(xdp, opts).ok()?;
    let datasets = doc.descendants().find(|n| n.is_element() && n.tag_name().name() == "datasets")?;
    let data = datasets.children().find(|n| n.is_element() && n.tag_name().name() == "data")?;
    Some(to_node(data, 0))
}

/// The `xfa:data` element of a datasets packet as the datasets writer reads it before changing it:
/// a packet of an array may use the `xfa` and `xdp` prefixes its XDP envelope declares, so it is
/// read inside an element declaring them when it doesn't parse alone, and the datasets element in
/// the XFA data namespace is preferred over another with the same local name. Reading the packet
/// any other way could miss the values the writer put in it.
pub(super) fn parse_datasets_packet(text: &str) -> Option<DataNode> {
    if crate::xml_nesting_depth(text) > crate::MAX_XML_DEPTH {
        return None;
    }
    let opts = || crate::xml::ParsingOptions { allow_dtd: false, nodes_limit: MAX_NODES };
    let wrapped;
    let doc = match crate::xml::Document::parse_with_options(text, opts()) {
        Ok(d) => d,
        Err(_) => {
            wrapped = format!("{}{text}{}", super::merge::WRAP_OPEN, super::merge::WRAP_CLOSE);
            crate::xml::Document::parse_with_options(&wrapped, opts()).ok()?
        }
    };
    let is = |n: &crate::xml::Node, name: &str| n.is_element() && n.tag_name().name() == name;
    let datasets = doc
        .descendants()
        .find(|n| is(n, "datasets") && n.tag_name().namespace() == Some(super::XFA_DATA_NS))
        .or_else(|| doc.descendants().find(|n| is(n, "datasets")))?;
    let data = datasets.children().find(|n| is(n, "data"))?;
    Some(to_node(data, 0))
}

/// The data path a SOM expression names: `form[0].#subform[0].name[1]` → `[(form, 0), (name, 1)]`.
/// Unnamed containers (`#subform`) have no data node.
pub fn som_to_path(som: &str) -> DataPath {
    som.split('.')
        .filter_map(|seg| {
            let seg = seg.trim();
            if seg.is_empty() || seg.starts_with('#') || seg.starts_with('$') {
                return None;
            }
            let (name, idx) = match seg.split_once('[') {
                Some((n, rest)) => (n, rest.trim_end_matches(']').parse::<usize>().unwrap_or(0)),
                None => (seg, 0),
            };
            Some((name.to_string(), idx.min(100_000)))
        })
        .collect()
}

/// Maximum speculative work descending into unrecognised data containers in one scope.
/// Exact child indexing is separately bounded by the parsed document's node limit.
const MAX_BIND_NODES: usize = 1000;

type ChildIndex<'a> = std::collections::HashMap<&'a str, Vec<&'a DataNode>>;

/// Limit a resolved relative path's owned bytes and all retained output paths of a write.
const MAX_BIND_PATH_BYTES: usize = 64 << 10;
pub(super) const MAX_BIND_OUTPUT_BYTES: usize = 64 << 20;

pub(super) fn charge_path(path: &[(String, usize)], remaining: &mut usize) -> Result<(), super::XfaError> {
    for (name, _) in path {
        *remaining = remaining
            .checked_sub(name.len().saturating_add(std::mem::size_of::<(String, usize)>()))
            .ok_or_else(|| super::XfaError::TooLarge("the XFA data binding paths exceed the write budget".into()))?;
    }
    Ok(())
}

struct RelativeNode<'a> {
    parent: Option<usize>,
    name: &'a str,
    index: usize,
}

/// Shared prefixes, borrowed names: each visited data node contributes at most one entry
/// regardless of how many descendant leaves name the same wrapping element.
#[derive(Default)]
struct ScopeValues<'a> {
    nodes: Vec<RelativeNode<'a>>,
    leaves: std::collections::HashMap<&'a str, Option<LeafGroup>>,
}

#[derive(Clone, Copy)]
struct LeafGroup {
    first: usize,
    count: usize,
}

impl ScopeValues<'_> {
    fn path(&self, leaf: &str, index: usize, repeated: impl FnOnce() -> bool) -> Result<Option<DataPath>, ()> {
        let Some(group) = self.leaves.get(leaf).and_then(|group| *group) else { return Ok(None) };
        // Multiple same-named sibling values belong to a repeated field only when the
        // template says so (or the requested instance is explicitly nonzero). A scalar
        // field still must not guess among namesakes.
        if index == 0 && group.count > 1 && !repeated() {
            return Ok(None);
        }
        let mut at = group.first;
        let mut path = DataPath::new();
        let mut remaining = MAX_BIND_PATH_BYTES;
        loop {
            let node = self.nodes.get(at).ok_or(())?;
            remaining = remaining.checked_sub(node.name.len().saturating_add(std::mem::size_of::<(String, usize)>())).ok_or(())?;
            // A new instance extends the existing, unambiguous sibling group in place.
            let ordinal = if at == group.first { index } else { node.index };
            path.push((node.name.to_owned(), ordinal));
            let Some(parent) = node.parent else { break };
            at = parent;
        }
        path.reverse();
        Ok(Some(path))
    }
}

pub(super) fn wrapped_bindings(doc: &super::Document) -> bool {
    crate::existing_layout(doc).is_none() && !crate::is_dynamic(doc)
}

/// Finds the data node of a static form's field inside a container absent from the template.
/// Each parent index and each known template scope are examined at most once per operation.
/// Known child scopes are never entered by the ancestor's search: the cached searches are
/// disjoint, so many fields cannot multiply the number of dataset children examined.
pub(super) struct Binder<'a> {
    data: &'a DataNode,
    template: Option<&'a Template>,
    // DataNodes are borrowed for the binder's lifetime; addresses are identity keys only.
    children: std::collections::HashMap<*const DataNode, ChildIndex<'a>>,
    scopes: std::collections::HashMap<*const DataNode, Option<ScopeValues<'a>>>,
}

impl<'a> Binder<'a> {
    pub(super) fn new(tpl: Option<&'a Template>, data: &'a DataNode) -> Self {
        Self { data, template: tpl, children: Default::default(), scopes: Default::default() }
    }

    /// The exact path wins. Missing or ambiguous values never redirect to a different scope.
    pub(super) fn path(&mut self, som: &str, path: DataPath) -> DataPath {
        self.wrapped(som, &path).ok().flatten().unwrap_or(path)
    }

    pub(super) fn checked_path(&mut self, som: &str, path: DataPath) -> Result<DataPath, super::XfaError> {
        match self.wrapped(som, &path) {
            Ok(Some(bound)) => Ok(bound),
            Ok(None) => Ok(path),
            // Exact parents and direct values have already been checked, including in wide
            // scopes. Only an incomplete speculative search remains an error.
            Err(()) => Err(super::XfaError::TooLarge("the XFA data binding search could not check every possible password field value".into())),
        }
    }

    /// Exact children of a data node are indexed once, even when wide. Each parsed node belongs
    /// to just one such index, so the complete exact lookup is bounded by the packet node limit;
    /// the more restrictive speculative search budget does not make an absent parent unknown.
    fn children_of(&mut self, node: &'a DataNode) -> &ChildIndex<'a> {
        self.children.entry(std::ptr::from_ref(node)).or_insert_with(|| {
            let mut index: ChildIndex<'a> = Default::default();
            for child in &node.children {
                index.entry(&child.name).or_default().push(child);
            }
            index
        })
    }

    fn scope(&mut self, path: &[(String, usize)]) -> Option<&'a DataNode> {
        let mut node = self.data;
        for (name, index) in path {
            node = self.children_of(node).get(name.as_str()).and_then(|nodes| nodes.get(*index)).copied()?;
        }
        Some(node)
    }

    fn wrapped(&mut self, som: &str, path: &[(String, usize)]) -> Result<Option<DataPath>, ()> {
        let (Some(tpl), Some(((leaf, index), parent))) = (self.template, path.split_last()) else { return Ok(None) };
        let Some(scope) = self.scope(parent) else { return Ok(None) };
        if self.children_of(scope).contains_key(leaf.as_str()) {
            return Ok(None);
        }
        // Reserve only scopes belonging to the actual template parent, not unrelated names
        // elsewhere in the form. Cache the completed search (or budget error), not an
        // unresolved template parent that another field's more precise SOM might identify.
        use std::collections::hash_map::Entry;
        let values = match self.scopes.entry(std::ptr::from_ref(scope)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let Some(containers) = child_scope_names(tpl, som, parent) else { return Ok(None) };
                entry.insert(scope_values(scope, &containers))
            }
        }
        .as_ref()
        .ok_or(())?;
        let Some(relative) = values.path(leaf, *index, || repeated_field(Some(tpl), som, path))? else { return Ok(None) };
        let mut bound = parent.to_vec();
        bound.extend(relative);
        Ok(Some(bound))
    }
}

/// Check the declared second instance of this field without guessing based on data alone.
fn repeated_field(tpl: Option<&Template>, som: &str, path: &[(String, usize)]) -> bool {
    let (Some(tpl), Some(((leaf, _), scope))) = (tpl, path.split_last()) else { return false };
    if let Some((parent, segment)) = som.rsplit_once('.') {
        let name = segment.split('[').next().unwrap_or_default();
        let sibling = format!("{parent}.{name}[1]");
        if matches!(template_object(tpl, &sibling), Some(Node::Field(_) | Node::ExclGroup(_))) {
            let sibling_path = data_path(tpl, &sibling);
            if sibling_path.last().is_some_and(|(other, i)| other == leaf && *i == 1) && sibling_path[..sibling_path.len() - 1] == *scope {
                return true;
            }
        }
    }
    // The root may be unnamed, in which case the canonical data path begins at a child
    // subform rather than a template root name. That same declared scope is still definitive.
    scope_at_data_path(tpl, scope).is_some_and(|children| matches!(named_at(children, leaf, 1, 0), Some(Node::Field(_) | Node::ExclGroup(_))))
}

/// Find every unique leaf group in one scope, recording ambiguity across different parents.
/// The work limit includes checking multi-select children, and no partial map is ever used.
fn scope_values<'a>(scope: &'a DataNode, containers: &std::collections::HashSet<&str>) -> Option<ScopeValues<'a>> {
    let mut values: ScopeValues<'a> = Default::default();
    let mut remaining = MAX_BIND_NODES;
    let mut pending = vec![(scope, None)];
    while let Some((node, at)) = pending.pop() {
        let mut counts = std::collections::HashMap::<&str, usize>::new();
        for child in &node.children {
            // Known child scopes belong to another template scope and do not consume the
            // speculative search budget. Their direct presence is checked once, without
            // recursing into them or allocating any speculative path for them.
            if containers.contains(child.name.as_str()) {
                continue;
            }
            remaining = remaining.checked_sub(1)?;
            let count = counts.entry(child.name.as_str()).or_default();
            let index = *count;
            *count += 1;
            remaining = remaining.checked_sub(child.children.len())?;
            let is_value = child.children.is_empty() || child.holds_picks();
            let below = values.nodes.len();
            values.nodes.push(RelativeNode { parent: at, name: &child.name, index });
            if is_value {
                values
                    .leaves
                    .entry(child.name.as_str())
                    .and_modify(|previous| match previous {
                        Some(group) if values.nodes[group.first].parent == at && group.count == index => group.count += 1,
                        _ => *previous = None,
                    })
                    .or_insert(Some(LeafGroup { first: below, count: 1 }));
            } else {
                pending.push((child, Some(below)));
            }
        }
        // Never extend a group of scalar siblings across existing structured siblings.
        for (name, total) in counts {
            if let Some(group) = values.leaves.get_mut(name)
                && group.is_some_and(|g| values.nodes[g.first].parent == at && g.count != total)
            {
                *group = None;
            }
        }
    }
    Some(values)
}

/// Locate an unambiguous canonical subform path, including forms whose root is unnamed.
fn scope_at_data_path<'a>(tpl: &'a Template, parent: &[(String, usize)]) -> Option<&'a [Node]> {
    let ((first, _), rest) = parent.split_first()?;
    let steps = match tpl.root.common.name.as_deref() {
        Some(root) if root == first => rest,
        Some(_) => return None,
        None => parent,
    };
    let mut children = tpl.root.children.as_slice();
    for (name, index) in steps {
        let Node::Subform(sf) = named_at(children, name, *index, 0)? else { return None };
        children = &sf.children;
    }
    Some(children)
}

/// Immediate data scopes of the actual template parent. Unnamed subforms and areas are
/// transparent to data paths; named subforms and exclusion groups are reserved but not entered.
fn child_scope_names<'a>(tpl: &'a Template, som: &str, parent: &[(String, usize)]) -> Option<std::collections::HashSet<&'a str>> {
    let root = parent.len() == 1 && tpl.root.common.name.as_deref() == parent.first().map(|(name, _)| name.as_str());
    let children = if root {
        tpl.root.children.as_slice()
    } else {
        // The SOM retains area names, which the canonical data path omits. Look for its real
        // named subform ancestor first, so repeated siblings with different templates stay apart.
        let mut prefixes = som;
        let mut found = None;
        while let Some((prefix, _)) = prefixes.rsplit_once('.') {
            if let Some(Node::Subform(sf)) = template_object(tpl, prefix)
                && data_path(tpl, prefix) == parent
            {
                found = Some(sf.children.as_slice());
                break;
            }
            prefixes = prefix;
        }
        found.or_else(|| scope_at_data_path(tpl, parent))?
    };
    let mut names = std::collections::HashSet::new();
    let mut pending = vec![children];
    while let Some(nodes) = pending.pop() {
        for node in nodes {
            match node {
                Node::Subform(sf) => match sf.common.name.as_deref() {
                    Some(name) => {
                        names.insert(name);
                    }
                    None => pending.push(&sf.children),
                },
                Node::Area(a) => pending.push(&a.children),
                Node::ExclGroup(group) => names.extend(group.common.name.as_deref()),
                _ => (),
            }
        }
    }
    Some(names)
}

/// The data path the object at `som` binds to: [`som_to_path`] without the areas on the way.
/// An area is a named container in the form, so it is part of SOM expressions, but only
/// subforms, exclusion groups and fields are data scopes: what an area holds binds under the
/// area's parent, as Adobe's viewers write it. The template tells which segments are areas;
/// segments it doesn't have (page-set objects, or a SOM from another template) are kept.
pub fn data_path(tpl: &Template, som: &str) -> DataPath {
    let mut out = DataPath::new();
    // The template children the next segment is looked up in; `None` until the root matched,
    // and again once a segment is not a container the template has.
    let mut level: Option<&[Node]> = None;
    let segments = som_to_path(som);
    let page_area_index = page_area_index(tpl, &segments);
    for (i, (name, index)) in segments.into_iter().enumerate() {
        // A page area's SOM index is the page made from it; see [`page_area_index`].
        let index = if i == 0 { page_area_index.unwrap_or(index) } else { index };
        let found = match level {
            None if i == 0 && tpl.root.common.name.as_deref() == Some(name.as_str()) => Some(Container::Children(&tpl.root.children)),
            None => None,
            Some(children) => match named(children, &name, 0) {
                Some(Node::Subform(sf)) => Some(Container::Children(&sf.children)),
                Some(Node::Area(a)) => Some(Container::Area(&a.children)),
                _ => None,
            },
        };
        match found {
            Some(Container::Area(children)) => level = Some(children),
            Some(Container::Children(children)) => {
                level = Some(children);
                out.push((name, index));
            }
            None => {
                level = None;
                out.push((name, index));
            }
        }
    }
    out
}

/// For a SOM path that starts at a page area (`Area[n].…`), the index its first segment takes in
/// the data path, `None` for any other path. Each page made from a page area has its own SOM
/// index, so the master content repeated on each page (a page number, an office-use box) binds
/// apart on every page. A field whose bind shares one data node (`match="global"`, or an
/// explicit data reference) binds as instance 0 on each page instead, so it shows the same value
/// on all of them (XFA 3.3, "Page Background": a page-background field binds only through an
/// explicit data reference).
fn page_area_index(tpl: &Template, segments: &[(String, usize)]) -> Option<usize> {
    let ((first, instance), rest) = segments.split_first()?;
    if tpl.root.common.name.as_deref() == Some(first.as_str()) {
        return None;
    }
    let areas = tpl.root.page_set.as_ref()?;
    let area = areas.areas.iter().find(|a| a.name.as_deref() == Some(first.as_str()))?;
    // The object the rest of the path names, inside the page area's own content.
    let mut nodes: &[Node] = &area.items;
    let mut target = None;
    for (name, index) in rest {
        let found = named_at(nodes, name, *index, 0)?;
        target = Some(found);
        nodes = match found {
            Node::Subform(sf) => &sf.children,
            Node::Area(a) => &a.children,
            _ => &[],
        };
    }
    let shared = matches!(target, Some(Node::Field(f)) if f.data_shared);
    Some(if shared { 0 } else { *instance })
}

enum Container<'a> {
    Children(&'a [Node]),
    /// Contents bind under the area's parent.
    Area(&'a [Node]),
}

/// The child of `nodes` named `name`, looking through unnamed subforms and areas (which have no
/// SOM segment of their own).
fn named<'a>(nodes: &'a [Node], name: &str, depth: usize) -> Option<&'a Node> {
    if depth > MAX_DEPTH {
        return None;
    }
    nodes.iter().find(|n| n.common().name.as_deref() == Some(name)).or_else(|| {
        nodes.iter().find_map(|n| match n {
            Node::Subform(sf) if sf.common.name.is_none() => named(&sf.children, name, depth + 1),
            Node::Area(a) if a.common.name.is_none() => named(&a.children, name, depth + 1),
            _ => None,
        })
    })
}

/// The child of `nodes` the SOM segment `name[index]` names, numbered as the form numbers its
/// objects ([`SomIndices`]): same-named siblings count up, and the instances of a repeating
/// subform take the numbers from its own on. Unnamed subforms and areas are looked through,
/// as [`named`] does.
fn named_at<'a>(nodes: &'a [Node], name: &str, index: usize, depth: usize) -> Option<&'a Node> {
    if depth > MAX_DEPTH {
        return None;
    }
    let sibs = SomIndices::of(nodes);
    let mut repeating = None;
    for (i, n) in nodes.iter().enumerate() {
        if n.common().name.as_deref() != Some(name) {
            continue;
        }
        let sib = sibs.at(i);
        if sib == index {
            return Some(n);
        }
        if sib < index && matches!(n, Node::Subform(sf) if sf.occur.max != Some(1)) {
            repeating = Some(n);
        }
    }
    repeating.or_else(|| {
        nodes.iter().find_map(|n| match n {
            Node::Subform(sf) if sf.common.name.is_none() => named_at(&sf.children, name, index, depth + 1),
            Node::Area(a) if a.common.name.is_none() => named_at(&a.children, name, index, depth + 1),
            _ => None,
        })
    })
}

/// The template field the object at a SOM path is an instance of, each segment's number counted
/// as the form counts it ([`named_at`]). `None` when the template has no such field, or it is
/// a button of an exclusion group (whose buttons take their value from the group).
pub(crate) fn template_field<'a>(tpl: &'a Template, som: &str) -> Option<&'a Field> {
    match template_object(tpl, som)? {
        Node::Field(f) => Some(f),
        _ => None,
    }
}

/// The template object (field, exclusion group, subform...) the object at a SOM path is an
/// instance of, found as [`template_field`] finds a field. `None` for the root and for a button
/// of an exclusion group.
pub(crate) fn template_object<'a>(tpl: &'a Template, som: &str) -> Option<&'a Node> {
    let path = som_to_path(som);
    let ((root, _), rest) = path.split_first()?;
    if tpl.root.common.name.as_deref() != Some(root.as_str()) {
        return None;
    }
    let ((last, last_index), inner) = rest.split_last()?;
    let mut children: &[Node] = &tpl.root.children;
    for (name, index) in inner {
        children = match named_at(children, name, *index, 0)? {
            Node::Subform(sf) => &sf.children,
            Node::Area(a) => &a.children,
            _ => return None,
        };
    }
    named_at(children, last, *last_index, 0)
}

/// Every field with an `id`, with the SOM path the layout gives it: the root subform's
/// fields under the root, a page area's under the area (as master pages lay them out), each
/// named object adding its name and its number among its siblings (repeating subforms as their
/// first instance). Bounded by [`MAX_DEPTH`].
pub(crate) fn fields_with_ids(tpl: &Template) -> Vec<(&str, String, &Field)> {
    fn walk<'a>(nodes: &'a [Node], som: &str, out: &mut Vec<(&'a str, String, &'a Field)>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let sibs = SomIndices::of(nodes);
        for (i, n) in nodes.iter().enumerate() {
            let here = match &n.common().name {
                Some(name) if som.is_empty() => format!("{name}[{}]", sibs.at(i)),
                Some(name) => format!("{som}.{name}[{}]", sibs.at(i)),
                None => som.to_string(),
            };
            match n {
                Node::Field(f) => {
                    if let Some(id) = &f.common.id {
                        out.push((id.as_str(), here, f));
                    }
                }
                Node::Subform(s) => {
                    walk(&s.children, &here, out, depth + 1);
                    if let Some(ps) = &s.page_set {
                        for a in &ps.areas {
                            walk(&a.items, &a.name.as_ref().map(|n| format!("{n}[0]")).unwrap_or_default(), out, depth + 1);
                        }
                    }
                }
                Node::Area(a) => walk(&a.children, &here, out, depth + 1),
                Node::ExclGroup(_) | Node::Draw(_) => {}
            }
        }
    }
    let mut out = Vec::new();
    let root = tpl.root.common.name.as_ref().map(|n| format!("{n}[0]")).unwrap_or_default();
    walk(&tpl.root.children, &root, &mut out, 1);
    if let Some(ps) = &tpl.root.page_set {
        for a in &ps.areas {
            walk(&a.items, &a.name.as_ref().map(|n| format!("{n}[0]")).unwrap_or_default(), &mut out, 1);
        }
    }
    out
}

pub(super) fn path_som(path: &DataPath) -> String {
    path.iter().map(|(n, i)| format!("{n}[{i}]")).collect::<Vec<_>>().join(".")
}

#[cfg(test)]
mod binding_budget_tests {
    use super::*;

    #[test]
    fn oversized_wrapping_path_cannot_amplify_a_single_name_across_many_candidates() {
        let leaf = |name: String| DataNode { name, ..DataNode::default() };
        let scope = DataNode {
            children: vec![DataNode {
                name: "wrapper".repeat(MAX_BIND_PATH_BYTES / 7 + 1),
                children: (0..100).map(|i| leaf(format!("field{i}"))).collect(),
                ..DataNode::default()
            }],
            ..DataNode::default()
        };
        let values = scope_values(&scope, &Default::default()).unwrap();
        // One node per shared path prefix, not one owned copy of that long name per leaf.
        assert_eq!(values.nodes.len(), 101);
        assert!(values.path("field0", 0, || false).is_err());
        assert!(values.path("field99", 0, || false).is_err());
    }
}
