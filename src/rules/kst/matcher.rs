//! The KST matcher algebra.
//!
//! A [`RawMatcher`] is the user-facing TOML/YAML shape; [`Matcher::compile`]
//! validates it (unknown kinds, bad regexes, empty conditions, misplaced
//! `stop_by`) and [`Matcher::matches`] evaluates it against one AST node and
//! its ancestors.
//!
//! All conditions present in one matcher must hold (logical AND), mirroring
//! ast-grep. `not` / `all` / `any` combine matchers, and `inside` / `has`
//! relate a node to its ancestors / descendants.

use super::node::{walk, Flow, Kind, Node, Visitor};
use super::resolve::Imports;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// What evaluation needs besides the tree: resolved imports and the source
/// text (for conditions on verbatim code).
pub(super) struct MatchCx<'s> {
    pub imports: &'s Imports,
    pub source: &'s str,
}

// ---------------------------------------------------------------------------
// Raw (user-facing) shape
// ---------------------------------------------------------------------------

/// A string or a list of strings; a list means "any of".
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    fn to_vec(&self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s.clone()],
            Self::Many(v) => v.clone(),
        }
    }
}

/// `arg = { name?, position?, value? }`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub(super) struct RawArg {
    /// Regex searched in a keyword argument's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 0-based index among the positional arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<usize>,
    /// Regex searched in the argument's verbatim source.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// `param = { name }`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawParam {
    /// Regex searched in the parameter name (without stars).
    pub name: String,
}

/// `children = { match, count? | min?/max? }`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawChildren {
    #[serde(rename = "match")]
    pub matcher: Box<RawMatcher>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<usize>,
}

/// One matcher table as written in the config.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, default)]
pub(super) struct RawMatcher {
    /// Node kind(s): see [`Kind::NAMES`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<OneOrMany>,
    /// Regex searched in the node's own identifier (function/class name,
    /// `Name` id, `Attribute` attr, or a call's last callee segment).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Import-resolved dotted name of a `Name` / `Attribute` node.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qualname: Option<OneOrMany>,
    /// Import-resolved dotted name of a call's callee.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callee: Option<OneOrMany>,
    /// Import-resolved decorator name(s) on a function or class.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decorated_with: Option<OneOrMany>,
    /// Some argument of a call satisfies all given fields.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arg: Option<RawArg>,
    /// Regex searched in some parameter name of a function or lambda.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<RawParam>,
    /// Regex searched in the verbatim source of a `while` / `if` test.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// Counts the direct children (as `konform ast` shows them) that match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub children: Option<RawChildren>,
    /// Some ancestor matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inside: Option<Box<RawMatcher>>,
    /// Some descendant matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub has: Option<Box<RawMatcher>>,
    /// The node does not match.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not: Option<Box<RawMatcher>>,
    /// Every listed matcher matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all: Option<Vec<RawMatcher>>,
    /// At least one listed matcher matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub any: Option<Vec<RawMatcher>>,
    /// Only valid inside `inside` / `has`: stop the search at the first
    /// ancestor / descendant matching this (that node is still tested
    /// against the relation first).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_by: Option<Box<RawMatcher>>,
}

// ---------------------------------------------------------------------------
// Compiled matcher
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct ArgMatcher {
    name: Option<Regex>,
    position: Option<usize>,
    value: Option<Regex>,
}

#[derive(Debug)]
struct Children {
    matcher: Box<Matcher>,
    min: usize,
    max: Option<usize>,
}

#[derive(Debug)]
struct Relation {
    matcher: Box<Matcher>,
    stop_by: Option<Box<Matcher>>,
}

#[derive(Debug)]
pub(super) struct Matcher {
    kinds: Vec<Kind>,
    name: Option<Regex>,
    qualnames: Vec<String>,
    callees: Vec<String>,
    decorators: Vec<String>,
    arg: Option<ArgMatcher>,
    param: Option<Regex>,
    condition: Option<Regex>,
    children: Option<Children>,
    inside: Option<Relation>,
    has: Option<Relation>,
    not: Option<Box<Matcher>>,
    all: Vec<Matcher>,
    any: Vec<Matcher>,
}

/// Fail with `what` when a list of alternatives is empty.
fn non_empty(list: Vec<String>, what: &str) -> Result<Vec<String>, String> {
    if list.is_empty() {
        Err(format!("'{what}' must not be an empty list"))
    } else {
        Ok(list)
    }
}

impl Matcher {
    pub(super) fn compile(raw: &RawMatcher) -> Result<Self, String> {
        Self::compile_inner(raw, false)
    }

    fn compile_inner(raw: &RawMatcher, stop_by_allowed: bool) -> Result<Self, String> {
        if raw.stop_by.is_some() && !stop_by_allowed {
            return Err("'stop_by' is only valid inside 'inside' or 'has'".into());
        }

        let kinds = match &raw.kind {
            Some(k) => non_empty(k.to_vec(), "kind")?
                .iter()
                .map(|s| Kind::parse(s))
                .collect::<Result<_, _>>()?,
            None => vec![],
        };
        let name = raw
            .name
            .as_deref()
            .map(|p| Regex::new(p).map_err(|e| format!("invalid regex in 'name': {e}")))
            .transpose()?;
        let regex = |p: &str, what: &str| {
            Regex::new(p).map_err(|e| format!("invalid regex in '{what}': {e}"))
        };
        let arg = match &raw.arg {
            None => None,
            Some(a) => {
                if raw.decorated_with.is_some() {
                    return Err("'arg' tests a call's arguments; match the decorator call \
                                with 'callee' instead"
                        .into());
                }
                if a.name.is_none() && a.position.is_none() && a.value.is_none() {
                    return Err("'arg' needs 'name', 'position' or 'value'".into());
                }
                if a.name.is_some() && a.position.is_some() {
                    return Err("'arg' cannot combine 'name' and 'position'".into());
                }
                Some(ArgMatcher {
                    name: a
                        .name
                        .as_deref()
                        .map(|p| regex(p, "arg.name"))
                        .transpose()?,
                    position: a.position,
                    value: a
                        .value
                        .as_deref()
                        .map(|p| regex(p, "arg.value"))
                        .transpose()?,
                })
            }
        };
        let param = raw
            .param
            .as_ref()
            .map(|p| regex(&p.name, "param.name"))
            .transpose()?;
        let condition = raw
            .condition
            .as_deref()
            .map(|p| regex(p, "condition"))
            .transpose()?;
        let children = raw
            .children
            .as_ref()
            .map(|c| {
                if c.count.is_some() && (c.min.is_some() || c.max.is_some()) {
                    return Err("'children.count' cannot combine with 'min' or 'max'".to_owned());
                }
                let (min, max) = match (c.count, c.min, c.max) {
                    (Some(n), _, _) => (n, Some(n)),
                    // An upper bound alone allows zero matches.
                    (None, None, Some(max)) => (0, Some(max)),
                    (None, min, max) => (min.unwrap_or(1), max),
                };
                if max.is_some_and(|m| min > m) {
                    return Err("'children.min' must not exceed 'max'".to_owned());
                }
                let matcher =
                    Self::compile(&c.matcher).map_err(|e| format!("in 'children.match': {e}"))?;
                Ok(Children {
                    matcher: Box::new(matcher),
                    min,
                    max,
                })
            })
            .transpose()?;
        let list = |field: &Option<OneOrMany>, what: &str| match field {
            Some(v) => non_empty(v.to_vec(), what),
            None => Ok(vec![]),
        };
        let all = raw
            .all
            .as_deref()
            .map(|v| Self::compile_list(v, "all"))
            .transpose()?
            .unwrap_or_default();
        let any = raw
            .any
            .as_deref()
            .map(|v| Self::compile_list(v, "any"))
            .transpose()?
            .unwrap_or_default();

        let compiled = Self {
            kinds,
            name,
            qualnames: list(&raw.qualname, "qualname")?,
            callees: list(&raw.callee, "callee")?,
            decorators: list(&raw.decorated_with, "decorated_with")?,
            arg,
            param,
            condition,
            children,
            inside: raw
                .inside
                .as_deref()
                .map(|r| Self::compile_relation(r, "inside"))
                .transpose()?,
            has: raw
                .has
                .as_deref()
                .map(|r| Self::compile_relation(r, "has"))
                .transpose()?,
            not: raw
                .not
                .as_deref()
                .map(|r| {
                    Self::compile(r)
                        .map(Box::new)
                        .map_err(|e| format!("in 'not': {e}"))
                })
                .transpose()?,
            all,
            any,
        };
        if compiled.is_unconstrained() {
            return Err("matcher has no conditions".into());
        }
        Ok(compiled)
    }

    fn compile_list(items: &[RawMatcher], what: &str) -> Result<Vec<Self>, String> {
        if items.is_empty() {
            return Err(format!("'{what}' must not be an empty list"));
        }
        items
            .iter()
            .enumerate()
            .map(|(i, m)| Self::compile(m).map_err(|e| format!("in '{what}[{i}]': {e}")))
            .collect()
    }

    fn compile_relation(raw: &RawMatcher, what: &str) -> Result<Relation, String> {
        let wrap = |e: String| format!("in '{what}': {e}");
        let mut body = raw.clone();
        let stop = body.stop_by.take();
        let matcher = Self::compile(&body).map_err(wrap)?;
        let stop_by = stop
            .as_deref()
            .map(|s| {
                Self::compile(s)
                    .map(Box::new)
                    .map_err(|e| format!("in '{what}.stop_by': {e}"))
            })
            .transpose()?;
        Ok(Relation {
            matcher: Box::new(matcher),
            stop_by,
        })
    }

    fn is_unconstrained(&self) -> bool {
        self.kinds.is_empty()
            && self.name.is_none()
            && self.qualnames.is_empty()
            && self.callees.is_empty()
            && self.decorators.is_empty()
            && self.arg.is_none()
            && self.param.is_none()
            && self.condition.is_none()
            && self.children.is_none()
            && self.inside.is_none()
            && self.has.is_none()
            && self.not.is_none()
            && self.all.is_empty()
            && self.any.is_empty()
    }

    // ── evaluation ──────────────────────────────────────────────────────────

    /// Does `node` (whose ancestors, outermost first, are `ancestors`) satisfy
    /// every condition of this matcher? Cheap checks run before the
    /// relational ones.
    pub(super) fn matches<'a>(&self, node: Node<'a>, ancestors: &[Node<'a>], cx: &MatchCx) -> bool {
        if !self.kinds.is_empty() && !node.kind().is_some_and(|k| self.kinds.contains(&k)) {
            return false;
        }
        if let Some(re) = &self.name {
            if !node.name().is_some_and(|n| re.is_match(n)) {
                return false;
            }
        }
        if !self.qualnames.is_empty()
            && !cx
                .imports
                .node_qualname(node)
                .is_some_and(|q| self.qualnames.contains(&q))
        {
            return false;
        }
        if !self.callees.is_empty()
            && !cx
                .imports
                .callee_qualname(node)
                .is_some_and(|q| self.callees.contains(&q))
        {
            return false;
        }
        if !self.decorators.is_empty()
            && !cx
                .imports
                .decorator_qualnames(node)
                .iter()
                .any(|q| self.decorators.contains(q))
        {
            return false;
        }
        if let Some(a) = &self.arg {
            let any = node.arguments().iter().any(|arg| {
                a.name
                    .as_ref()
                    .is_none_or(|re| arg.name.is_some_and(|n| re.is_match(n)))
                    && a.position.is_none_or(|p| arg.position == Some(p))
                    && a.value
                        .as_ref()
                        .is_none_or(|re| re.is_match(arg.value.text(cx.source)))
            });
            if !any {
                return false;
            }
        }
        if let Some(re) = &self.param {
            if !node.params().iter().any(|p| re.is_match(p.name)) {
                return false;
            }
        }
        if let Some(re) = &self.condition {
            if !node
                .condition_span()
                .is_some_and(|s| re.is_match(s.text(cx.source)))
            {
                return false;
            }
        }
        if let Some(not) = &self.not {
            if not.matches(node, ancestors, cx) {
                return false;
            }
        }
        if !self.all.iter().all(|m| m.matches(node, ancestors, cx)) {
            return false;
        }
        if !self.any.is_empty() && !self.any.iter().any(|m| m.matches(node, ancestors, cx)) {
            return false;
        }
        if let Some(rel) = &self.inside {
            if !inside(rel, ancestors, cx) {
                return false;
            }
        }
        if let Some(rel) = &self.has {
            if !has(rel, node, ancestors, cx) {
                return false;
            }
        }
        if let Some(c) = &self.children {
            let count = count_children(c, node, ancestors, cx);
            if count < c.min || c.max.is_some_and(|m| count > m) {
                return false;
            }
        }
        true
    }
}

/// Walk the ancestors from the nearest outwards.
fn inside<'a>(rel: &Relation, ancestors: &[Node<'a>], cx: &MatchCx) -> bool {
    for (i, &ancestor) in ancestors.iter().enumerate().rev() {
        let above = &ancestors[..i];
        if rel.matcher.matches(ancestor, above, cx) {
            return true;
        }
        if rel
            .stop_by
            .as_ref()
            .is_some_and(|s| s.matches(ancestor, above, cx))
        {
            return false;
        }
    }
    false
}

struct HasFinder<'m, 'a> {
    rel: &'m Relation,
    cx: &'m MatchCx<'m>,
    /// Ancestors of the node being visited; kept balanced with
    /// `leave_node`, which the traversal calls even for skipped nodes.
    path: Vec<Node<'a>>,
    found: bool,
}

impl<'a> Visitor<'a> for HasFinder<'_, 'a> {
    fn enter(&mut self, node: Node<'a>) -> Flow {
        let signal = if self.found {
            Flow::Skip
        } else if self.rel.matcher.matches(node, &self.path, self.cx) {
            self.found = true;
            Flow::Skip
        } else if self
            .rel
            .stop_by
            .as_ref()
            .is_some_and(|s| s.matches(node, &self.path, self.cx))
        {
            Flow::Skip
        } else {
            Flow::Descend
        };
        self.path.push(node);
        signal
    }

    fn leave(&mut self, _node: Node<'a>) {
        self.path.pop();
    }
}

fn has<'a>(rel: &Relation, node: Node<'a>, ancestors: &[Node<'a>], cx: &MatchCx) -> bool {
    let mut path = ancestors.to_vec();
    path.push(node);
    let mut finder = HasFinder {
        rel,
        cx,
        path,
        found: false,
    };
    walk(node, &mut finder);
    finder.found
}

struct ChildCounter<'m, 'a> {
    matcher: &'m Matcher,
    cx: &'m MatchCx<'m>,
    path: Vec<Node<'a>>,
    count: usize,
}

impl<'a> Visitor<'a> for ChildCounter<'_, 'a> {
    fn enter(&mut self, node: Node<'a>) -> Flow {
        // `walk` visits only the descendants of the root, never the root.
        let signal = if node.kind().is_some() {
            if self.matcher.matches(node, &self.path, self.cx) {
                self.count += 1;
            }
            Flow::Skip
        } else {
            Flow::Descend
        };
        self.path.push(node);
        signal
    }

    fn leave(&mut self, _node: Node<'a>) {
        self.path.pop();
    }
}

/// Number of direct children of `node` (nearest descendants that have a
/// kind) matching the `children` matcher.
fn count_children<'a>(c: &Children, node: Node<'a>, ancestors: &[Node<'a>], cx: &MatchCx) -> usize {
    let mut path = ancestors.to_vec();
    path.push(node);
    let mut counter = ChildCounter {
        matcher: &c.matcher,
        cx,
        path,
        count: 0,
    };
    walk(node, &mut counter);
    counter.count
}
