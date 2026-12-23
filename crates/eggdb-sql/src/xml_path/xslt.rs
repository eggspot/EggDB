//! XSLT 1.0 (#360), written from the W3C recommendation, for xml2's `xslt_process`: templates
//! with patterns, modes and priorities, the built-in template rules, named templates with
//! parameters, `for-each`, `sort`, `if`, `choose`, `copy`, `copy-of`, attribute value
//! templates, variables, literal result elements and the `xml`, `html` and `text` output
//! methods. A stylesheet reaches nothing outside itself: `import`, `include` and `document()`
//! are refused.

use super::{
    Axis, CURRENT, Context, Document, Expr, Kind, Outcome, Target, Test, Variable, XPath, escape, invalid, ordered, text_number,
};
use crate::error::{SqlError, SqlResult, SqlState};

const NAMESPACE: &str = "http://www.w3.org/1999/XSL/Transform";
const MOST_TEMPLATE_DEPTH: usize = 400;
const MOST_OUTPUT_BYTES: usize = 256 << 20;
const HTML_WITHOUT_END: [&str; 13] =
    ["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "wbr"];

fn failed(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::EXTERNAL_ROUTINE_EXCEPTION, format!("failed to apply stylesheet: {}", message.into()))
}

fn malformed(message: impl Into<String>) -> SqlError {
    SqlError::new(SqlState::EXTERNAL_ROUTINE_EXCEPTION, format!("failed to parse stylesheet: {}", message.into()))
}

pub(super) fn system_property(name: &str) -> &'static str {
    match name.rsplit(':').next().unwrap_or(name) {
        "version" => "1.0",
        "vendor" => "EggDB",
        "vendor-url" => "https://github.com/eggspot/EggDB",
        _ => "",
    }
}

/// `format-number()`: `number` in a pattern such as `#,##0.00`, with an optional second
/// pattern, after `;`, for negative numbers.
pub(super) fn formatted_number(number: f64, pattern: &str) -> String {
    if number.is_nan() {
        return "NaN".to_owned();
    }
    let (positive, negative) = pattern.split_once(';').map_or((pattern, None), |(positive, negative)| (positive, Some(negative)));
    let is_negative = number < 0.0;
    let chosen = if is_negative { negative.unwrap_or(positive) } else { positive };
    let is_digit = |character: char| matches!(character, '#' | '0' | ',' | '.');
    let start = chosen.find(is_digit).unwrap_or(chosen.len());
    let end = chosen.rfind(is_digit).map_or(start, |at| at + 1);
    let (prefix, body, suffix) = (&chosen[..start], &chosen[start..end], &chosen[end..]);
    let scale = if chosen.contains('%') {
        100.0
    } else if chosen.contains('\u{2030}') {
        1000.0
    } else {
        1.0
    };
    let sign = if is_negative && negative.is_none() { "-" } else { "" };
    if number.is_infinite() {
        return format!("{sign}{prefix}Infinity{suffix}");
    }
    let (whole, fraction) = body.split_once('.').unwrap_or((body, ""));
    let least_whole = whole.matches('0').count();
    let least_fraction = fraction.matches('0').count();
    let most_fraction = fraction.chars().filter(|character| matches!(character, '#' | '0')).count();
    let group = whole.rfind(',').map(|at| whole.len() - at - 1).filter(|size| *size > 0);
    let text = format!("{:.most_fraction$}", number.abs() * scale);
    let (digits, decimals) = text.split_once('.').unwrap_or((&text, ""));
    let kept = decimals.trim_end_matches('0').len().max(least_fraction);
    let decimals = decimals.get(..kept).unwrap_or(decimals);
    let digits = if digits == "0" && least_whole == 0 && !decimals.is_empty() { "" } else { digits };
    let digits = format!("{digits:0>least_whole$}");
    let grouped = match group {
        Some(size) => {
            let mut out = String::new();
            for (at, digit) in digits.chars().enumerate() {
                if at > 0 && (digits.len() - at).is_multiple_of(size) {
                    out.push(',');
                }
                out.push(digit);
            }
            out
        }
        None => digits,
    };
    let point = if decimals.is_empty() { "" } else { "." };
    format!("{sign}{prefix}{grouped}{point}{decimals}{suffix}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Method {
    Xml,
    Html,
    Text,
}

struct Rule {
    pattern: Expr,
    mode: String,
    priority: f64,
    body: usize,
}

struct Stylesheet {
    document: Document,
    prefix: String,
    root: usize,
    rules: Vec<Rule>,
    method: Option<Method>,
    omits_declaration: bool,
    encoding: Option<String>,
    stripped: Vec<String>,
    preserved: Vec<String>,
    namespaces: Vec<(String, String)>,
}

fn default_priority(pattern: &Expr) -> f64 {
    let Expr::Path { absolute: false, start: None, steps } = pattern else {
        return 0.5;
    };
    match steps.as_slice() {
        [step] if step.predicates.is_empty() && matches!(step.axis, Axis::Child | Axis::Attribute) => match step.test {
            Test::Name(_) => 0.0,
            _ => -0.5,
        },
        _ => 0.5,
    }
}

fn alternatives(pattern: Expr, out: &mut Vec<Expr>) {
    match pattern {
        Expr::Union(left, right) => {
            alternatives(*left, out);
            alternatives(*right, out);
        }
        single => out.push(single),
    }
}

impl Stylesheet {
    fn parse(text: &str) -> SqlResult<Self> {
        let document = Document::parse(text, true).map_err(|error| malformed(error.message()))?;
        let root = document.child_elements(0).first().copied().ok_or_else(|| malformed("it has no root element"))?;
        let namespaces: Vec<(String, String)> = document
            .attributes_of(root)
            .iter()
            .filter(|(name, _)| name == "xmlns" || name.starts_with("xmlns:"))
            .cloned()
            .collect();
        let prefix = namespaces
            .iter()
            .find(|(_, address)| address == NAMESPACE)
            .map(|(name, _)| name.strip_prefix("xmlns").unwrap_or(name).trim_start_matches(':').to_owned())
            .ok_or_else(|| malformed("its root element does not declare the XSLT namespace"))?;
        let excluded: Vec<String> = ["exclude-result-prefixes", "extension-element-prefixes"]
            .iter()
            .filter_map(|name| document.attribute(root, name))
            .flat_map(str::split_whitespace)
            .map(|name| if name == "#default" { "xmlns".to_owned() } else { format!("xmlns:{name}") })
            .collect();
        let mut sheet = Self {
            namespaces: namespaces
                .into_iter()
                .filter(|(name, address)| address != NAMESPACE && !excluded.contains(name))
                .collect(),
            prefix,
            root,
            rules: Vec::new(),
            method: None,
            omits_declaration: false,
            encoding: None,
            stripped: Vec::new(),
            preserved: Vec::new(),
            document,
        };
        match sheet.instruction(root) {
            Some("stylesheet" | "transform") => sheet.read_top_level()?,
            Some(_) => return Err(malformed("its root element is not a stylesheet")),
            None => sheet.add_rules("/", root, None, "")?,
        }
        Ok(sheet)
    }

    /// The XSLT instruction element `node` is, without its prefix.
    fn instruction(&self, node: usize) -> Option<&str> {
        let Kind::Element { name, .. } = &self.document.nodes.get(node)?.kind else {
            return None;
        };
        match name.split_once(':') {
            Some((prefix, local)) => (prefix == self.prefix).then_some(local),
            None => self.prefix.is_empty().then_some(name.as_str()),
        }
    }

    fn attribute(&self, node: usize, name: &str) -> Option<&str> {
        self.document.attribute(node, name)
    }

    fn required(&self, node: usize, name: &str) -> SqlResult<&str> {
        self.attribute(node, name).ok_or_else(|| {
            malformed(format!("{} has no {name} attribute", self.instruction(node).unwrap_or("an element")))
        })
    }

    fn add_rules(&mut self, pattern: &str, body: usize, priority: Option<f64>, mode: &str) -> SqlResult<()> {
        let compiled = XPath::compile(pattern).map_err(|error| malformed(error.message()))?;
        let mut patterns = Vec::new();
        alternatives(compiled.expr, &mut patterns);
        for pattern in patterns {
            self.rules.push(Rule {
                priority: priority.unwrap_or_else(|| default_priority(&pattern)),
                pattern,
                mode: mode.to_owned(),
                body,
            });
        }
        Ok(())
    }

    fn read_top_level(&mut self) -> SqlResult<()> {
        for node in self.document.child_elements(self.root) {
            let Some(instruction) = self.instruction(node).map(str::to_owned) else {
                continue;
            };
            let names = |sheet: &Self| -> SqlResult<Vec<String>> {
                Ok(sheet.required(node, "elements")?.split_whitespace().map(str::to_owned).collect())
            };
            match instruction.as_str() {
                "template" => {
                    let priority = self
                        .attribute(node, "priority")
                        .map(|text| text.trim().parse::<f64>().map_err(|_| malformed("a template's priority is not a number")))
                        .transpose()?;
                    let mode = self.attribute(node, "mode").unwrap_or_default().to_owned();
                    if let Some(pattern) = self.attribute(node, "match").map(str::to_owned) {
                        self.add_rules(&pattern, node, priority, &mode)?;
                    } else if self.attribute(node, "name").is_none() {
                        return Err(malformed("a template has neither a match nor a name attribute"));
                    }
                }
                "output" => {
                    self.method = match self.attribute(node, "method") {
                        Some("html") => Some(Method::Html),
                        Some("text") => Some(Method::Text),
                        Some("xml") => Some(Method::Xml),
                        _ => self.method,
                    };
                    self.omits_declaration |= self.attribute(node, "omit-xml-declaration") == Some("yes");
                    self.encoding = self.attribute(node, "encoding").map(str::to_owned).or(self.encoding.take());
                }
                "strip-space" => {
                    let listed = names(self)?;
                    self.stripped.extend(listed);
                }
                "preserve-space" => {
                    let listed = names(self)?;
                    self.preserved.extend(listed);
                }
                "variable" | "param" | "decimal-format" | "namespace-alias" => {}
                "import" | "include" => {
                    return Err(malformed(format!("xsl:{instruction} reads another file, which EggDB does not do")));
                }
                other => return Err(malformed(format!("xsl:{other} is not supported"))),
            }
        }
        Ok(())
    }

    fn strips(&self, element: &str) -> bool {
        let names = |listed: &[String], wanted: &str| listed.iter().any(|name| name == wanted);
        names(&self.stripped, element) || (names(&self.stripped, "*") && !names(&self.preserved, element))
    }

    /// `document` without the white space the stylesheet strips.
    fn without_stripped_space(&self, mut document: Document) -> Document {
        if self.stripped.is_empty() {
            return document;
        }
        for node in 0..document.nodes.len() {
            let strips = document.element_name(node).is_some_and(|name| self.strips(name));
            if !strips {
                continue;
            }
            let kept: Vec<usize> = document.nodes[node]
                .children
                .iter()
                .copied()
                .filter(|child| !matches!(&document.nodes[*child].kind, Kind::Text(text) if text.trim().is_empty()))
                .collect();
            document.nodes[node].children = kept;
        }
        document
    }
}

/// The result being written: markup, and the text alone that a variable or an attribute
/// takes.
#[derive(Default)]
struct Output {
    markup: String,
    text: String,
    open: Option<(String, Vec<(String, String)>)>,
    elements: usize,
    is_html: bool,
    raw_text: usize,
}

impl Output {
    fn close_start(&mut self) {
        if let Some((name, attributes)) = self.open.take() {
            self.markup.push('<');
            self.markup.push_str(&name);
            for (name, value) in attributes {
                self.markup.push_str(&format!(" {name}=\"{}\"", escape(&value, true)));
            }
            self.markup.push('>');
        }
    }

    fn start(&mut self, name: &str) {
        self.close_start();
        self.open = Some((name.to_owned(), Vec::new()));
        self.elements += 1;
        if self.is_html && matches!(name.to_ascii_lowercase().as_str(), "script" | "style") {
            self.raw_text += 1;
        }
    }

    fn attribute(&mut self, name: &str, value: String) -> SqlResult<()> {
        let Some((_, attributes)) = &mut self.open else {
            return Err(failed(format!("attribute {name} comes after the content of its element")));
        };
        match attributes.iter_mut().find(|(known, _)| known == name) {
            Some((_, known)) => *known = value,
            None => attributes.push((name.to_owned(), value)),
        }
        Ok(())
    }

    fn end(&mut self, name: &str) {
        let is_empty = self.open.is_some();
        self.close_start();
        let lower = name.to_ascii_lowercase();
        if self.is_html {
            if matches!(lower.as_str(), "script" | "style") {
                self.raw_text = self.raw_text.saturating_sub(1);
            }
            if HTML_WITHOUT_END.contains(&lower.as_str()) {
                return;
            }
        } else if is_empty {
            self.markup.pop();
            self.markup.push_str("/>");
            return;
        }
        self.markup.push_str(&format!("</{name}>"));
    }

    fn add_text(&mut self, text: &str, escapes: bool) {
        if text.is_empty() {
            return;
        }
        self.close_start();
        self.text.push_str(text);
        if escapes && self.raw_text == 0 {
            self.markup.push_str(&escape(text, false));
        } else {
            self.markup.push_str(text);
        }
    }

    fn add_markup(&mut self, markup: &str, text: &str) {
        self.close_start();
        self.markup.push_str(markup);
        self.text.push_str(text);
    }
}

struct Transformation<'s> {
    sheet: &'s Stylesheet,
    source: &'s Document,
    globals: Vec<Variable>,
    depth: usize,
}

struct Place {
    node: Target,
    position: usize,
    size: usize,
    mode: String,
    variables: Vec<Variable>,
}

impl Place {
    fn context(&self) -> Context<'_> {
        Context { target: self.node, position: self.position, size: self.size, variables: &self.variables }
    }

    /// Makes `current()` answer the node of this place.
    fn with_current(mut self) -> Self {
        self.variables.retain(|(name, _)| name != CURRENT);
        self.variables.push((CURRENT.to_owned(), Outcome::Nodes(vec![self.node])));
        self
    }
}

impl<'s> Transformation<'s> {
    fn evaluated(&self, expression: &str, place: &Place) -> SqlResult<Outcome> {
        let compiled = XPath::compile(expression).map_err(|error| malformed(error.message()))?;
        self.source.evaluate(&compiled.expr, place.context()).map_err(|error| failed(error.message()))
    }

    fn text(&self, expression: &str, place: &Place) -> SqlResult<String> {
        Ok(self.source.string_of(&self.evaluated(expression, place)?))
    }

    fn holds(&self, expression: &str, place: &Place) -> SqlResult<bool> {
        Ok(Document::boolean_of(&self.evaluated(expression, place)?))
    }

    /// An attribute value template: text with expressions in braces.
    fn filled(&self, template: &str, place: &Place) -> SqlResult<String> {
        let mut out = String::new();
        let mut rest = template;
        while let Some(at) = rest.find(['{', '}']) {
            out.push_str(&rest[..at]);
            let tail = &rest[at..];
            if let Some(after) = tail.strip_prefix("{{") {
                out.push('{');
                rest = after;
            } else if let Some(after) = tail.strip_prefix("}}") {
                out.push('}');
                rest = after;
            } else if let Some(inside) = tail.strip_prefix('{') {
                let end = inside.find('}').ok_or_else(|| malformed("an attribute value template is not closed"))?;
                out.push_str(&self.text(&inside[..end], place)?);
                rest = &inside[end + 1..];
            } else {
                return Err(malformed("an attribute value template has a stray }"));
            }
        }
        out.push_str(rest);
        Ok(out)
    }

    fn parent(&self, node: Target) -> Option<Target> {
        match node {
            Target::Attribute(element, _) => Some(Target::Node(element)),
            Target::Node(id) => self.source.nodes.get(id)?.parent.map(Target::Node),
        }
    }

    fn matches_pattern(&self, pattern: &Expr, node: Target, variables: &[Variable]) -> SqlResult<bool> {
        if let Expr::Path { steps, .. } = pattern
            && let Some(last) = steps.last()
            && !self.source.matches(node, &last.test, last.axis)
        {
            return Ok(false);
        }
        let mut from = Some(node);
        while let Some(target) = from {
            let context = Context { target, position: 1, size: 1, variables };
            if let Outcome::Nodes(selected) = self.source.evaluate(pattern, context)?
                && selected.contains(&node)
            {
                return Ok(true);
            }
            if matches!(pattern, Expr::Path { absolute: true, .. }) {
                return Ok(false);
            }
            from = self.parent(target);
        }
        Ok(false)
    }

    fn rule_for(&self, node: Target, mode: &str) -> SqlResult<Option<usize>> {
        let mut best: Option<&Rule> = None;
        for rule in self.sheet.rules.iter().filter(|rule| rule.mode == mode) {
            if best.is_some_and(|best| best.priority > rule.priority) {
                continue;
            }
            if self.matches_pattern(&rule.pattern, node, &self.globals)? {
                best = Some(rule);
            }
        }
        Ok(best.map(|rule| rule.body))
    }

    /// Applies the best template to `node`, or the built-in rule when none matches.
    fn apply_to(&mut self, place: Place, parameters: &[Variable], out: &mut Output) -> SqlResult<()> {
        match self.rule_for(place.node, &place.mode)? {
            Some(body) => self.run_template(body, place, parameters, out),
            None => match place.node {
                Target::Attribute(..) => {
                    out.add_text(&self.source.string_value(place.node), true);
                    Ok(())
                }
                Target::Node(id) => match &self.source.nodes[id].kind {
                    Kind::Text(text) => {
                        out.add_text(text, true);
                        Ok(())
                    }
                    Kind::Comment(_) | Kind::Instruction { .. } => Ok(()),
                    Kind::Document | Kind::Element { .. } => {
                        let children = self.source.nodes[id].children.iter().map(|child| Target::Node(*child)).collect();
                        self.apply_to_all(children, &place.mode, &[], out)
                    }
                },
            },
        }
    }

    fn apply_to_all(&mut self, nodes: Vec<Target>, mode: &str, parameters: &[Variable], out: &mut Output) -> SqlResult<()> {
        self.depth += 1;
        if self.depth > MOST_TEMPLATE_DEPTH {
            return Err(failed(format!("templates call each other more than {MOST_TEMPLATE_DEPTH} deep")));
        }
        let size = nodes.len();
        for (index, node) in nodes.into_iter().enumerate() {
            let place = Place {
                node,
                position: index + 1,
                size,
                mode: mode.to_owned(),
                variables: self.globals.clone(),
            };
            self.apply_to(place.with_current(), parameters, out)?;
        }
        self.depth -= 1;
        Ok(())
    }

    fn run_template(&mut self, body: usize, mut place: Place, parameters: &[Variable], out: &mut Output) -> SqlResult<()> {
        crate::cancel::check()?;
        if out.markup.len() > MOST_OUTPUT_BYTES {
            return Err(failed(format!("the result is larger than {MOST_OUTPUT_BYTES} bytes")));
        }
        if self.sheet.instruction(body) == Some("template") {
            self.run_body(body, &mut place, parameters, out)
        } else {
            self.run_node(body, &mut place, out)
        }
    }

    /// Runs the content of `node`; its variables end with it.
    fn run_body(&mut self, node: usize, place: &mut Place, parameters: &[Variable], out: &mut Output) -> SqlResult<()> {
        let sheet = self.sheet;
        let known = place.variables.len();
        for &child in &sheet.document.nodes[node].children {
            if sheet.instruction(child) == Some("param") {
                let name = sheet.required(child, "name")?;
                let value = match parameters.iter().find(|(given, _)| given == name) {
                    Some((_, value)) => value.clone(),
                    None => self.value_of(child, place)?,
                };
                place.variables.push((name.to_owned(), value));
                continue;
            }
            self.run_node(child, place, out)?;
        }
        place.variables.truncate(known);
        Ok(())
    }

    fn fragment(&mut self, node: usize, place: &mut Place, is_html: bool) -> SqlResult<Output> {
        let mut out = Output { is_html, ..Output::default() };
        self.run_body(node, place, &[], &mut out)?;
        out.close_start();
        Ok(out)
    }

    /// The value of a `variable`, `param` or `with-param` element.
    fn value_of(&mut self, node: usize, place: &mut Place) -> SqlResult<Outcome> {
        if let Some(select) = self.sheet.attribute(node, "select") {
            return self.evaluated(select, place);
        }
        if self.sheet.document.nodes[node].children.is_empty() {
            return Ok(Outcome::Text(String::new()));
        }
        let made = self.fragment(node, place, false)?;
        Ok(Outcome::Fragment(made.text, made.markup))
    }

    fn given_parameters(&mut self, node: usize, place: &mut Place) -> SqlResult<Vec<Variable>> {
        let sheet = self.sheet;
        let mut given = Vec::new();
        for child in sheet.document.child_elements(node) {
            if sheet.instruction(child) == Some("with-param") {
                let name = sheet.required(child, "name")?.to_owned();
                given.push((name, self.value_of(child, place)?));
            }
        }
        Ok(given)
    }

    /// The nodes `select` names, sorted by the `sort` elements in `node`.
    fn selected(&self, node: usize, select: Option<&str>, place: &Place) -> SqlResult<Vec<Target>> {
        let nodes = match select {
            Some(select) => match self.evaluated(select, place)? {
                Outcome::Nodes(nodes) => ordered(nodes),
                _ => return Err(failed(format!("{select} does not select nodes"))),
            },
            None => match place.node {
                Target::Node(id) => self.source.nodes[id].children.iter().map(|child| Target::Node(*child)).collect(),
                Target::Attribute(..) => Vec::new(),
            },
        };
        let sorts: Vec<usize> = self
            .sheet
            .document
            .child_elements(node)
            .into_iter()
            .filter(|child| self.sheet.instruction(*child) == Some("sort"))
            .collect();
        if sorts.is_empty() {
            return Ok(nodes);
        }
        let mut orders = Vec::with_capacity(sorts.len());
        for sort in &sorts {
            let filled = |name: &str| self.sheet.attribute(*sort, name).map(|text| self.filled(text, place)).transpose();
            orders.push((
                self.sheet.attribute(*sort, "select").unwrap_or("."),
                filled("order")?.as_deref() == Some("descending"),
                filled("data-type")?.as_deref() == Some("number"),
            ));
        }
        let size = nodes.len();
        let mut keyed = Vec::with_capacity(size);
        for (index, node) in nodes.into_iter().enumerate() {
            let own = Place {
                node,
                position: index + 1,
                size,
                mode: String::new(),
                variables: place.variables.clone(),
            }
            .with_current();
            let keys = orders.iter().map(|(select, ..)| self.text(select, &own)).collect::<SqlResult<Vec<String>>>()?;
            keyed.push((keys, node));
        }
        keyed.sort_by(|(left, _), (right, _)| {
            orders
                .iter()
                .zip(left.iter().zip(right))
                .map(|((_, descending, is_number), (left, right))| {
                    let order = if *is_number {
                        let (left, right) = (text_number(left), text_number(right));
                        left.partial_cmp(&right).unwrap_or_else(|| right.is_nan().cmp(&left.is_nan()))
                    } else {
                        left.to_lowercase().cmp(&right.to_lowercase()).then_with(|| right.cmp(left))
                    };
                    if *descending { order.reverse() } else { order }
                })
                .find(|order| order.is_ne())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(keyed.into_iter().map(|(_, node)| node).collect())
    }

    fn run_node(&mut self, node: usize, place: &mut Place, out: &mut Output) -> SqlResult<()> {
        let sheet = self.sheet;
        match &sheet.document.nodes[node].kind {
            Kind::Text(text) => {
                if !text.trim().is_empty() {
                    out.add_text(text, true);
                }
                Ok(())
            }
            Kind::Element { name, attributes } => match sheet.instruction(node) {
                Some(instruction) => self.run_instruction(instruction, node, place, out),
                None => {
                    let is_outermost = out.elements == 0;
                    out.start(name);
                    if is_outermost {
                        for (name, address) in &sheet.namespaces {
                            out.attribute(name, address.clone())?;
                        }
                    }
                    let own_prefix = format!("{}:", sheet.prefix);
                    for (name, value) in attributes {
                        let is_instruction = !sheet.prefix.is_empty() && name.starts_with(&own_prefix);
                        if is_instruction || value == NAMESPACE {
                            continue;
                        }
                        let value = self.filled(value, place)?;
                        out.attribute(name, value)?;
                    }
                    self.run_body(node, place, &[], out)?;
                    out.end(name);
                    Ok(())
                }
            },
            _ => Ok(()),
        }
    }

    fn run_instruction(&mut self, instruction: &str, node: usize, place: &mut Place, out: &mut Output) -> SqlResult<()> {
        let sheet = self.sheet;
        let writes_raw = sheet.attribute(node, "disable-output-escaping") == Some("yes");
        match instruction {
            "apply-templates" => {
                let nodes = self.selected(node, sheet.attribute(node, "select"), place)?;
                let parameters = self.given_parameters(node, place)?;
                self.apply_to_all(nodes, sheet.attribute(node, "mode").unwrap_or_default(), &parameters, out)?;
            }
            "call-template" => {
                let name = sheet.required(node, "name")?;
                let template = sheet
                    .document
                    .child_elements(sheet.root)
                    .into_iter()
                    .find(|child| sheet.instruction(*child) == Some("template") && sheet.attribute(*child, "name") == Some(name))
                    .ok_or_else(|| failed(format!("there is no template named {name}")))?;
                let parameters = self.given_parameters(node, place)?;
                self.depth += 1;
                if self.depth > MOST_TEMPLATE_DEPTH {
                    return Err(failed(format!("templates call each other more than {MOST_TEMPLATE_DEPTH} deep")));
                }
                let called = Place {
                    node: place.node,
                    position: place.position,
                    size: place.size,
                    mode: place.mode.clone(),
                    variables: self.globals.clone(),
                };
                self.run_template(template, called.with_current(), &parameters, out)?;
                self.depth -= 1;
            }
            "value-of" => {
                let text = self.text(sheet.required(node, "select")?, place)?;
                out.add_text(&text, !writes_raw);
            }
            "text" => out.add_text(&sheet.document.text_of(node), !writes_raw),
            "for-each" => {
                let nodes = self.selected(node, Some(sheet.required(node, "select")?), place)?;
                let size = nodes.len();
                for (index, target) in nodes.into_iter().enumerate() {
                    crate::cancel::check()?;
                    let mut inner = Place {
                        node: target,
                        position: index + 1,
                        size,
                        mode: place.mode.clone(),
                        variables: place.variables.clone(),
                    }
                    .with_current();
                    self.run_body(node, &mut inner, &[], out)?;
                }
            }
            "if" => {
                if self.holds(sheet.required(node, "test")?, place)? {
                    self.run_body(node, place, &[], out)?;
                }
            }
            "choose" => {
                for branch in sheet.document.child_elements(node) {
                    let chosen = match sheet.instruction(branch) {
                        Some("when") => self.holds(sheet.required(branch, "test")?, place)?,
                        Some("otherwise") => true,
                        _ => return Err(malformed("xsl:choose holds only xsl:when and xsl:otherwise")),
                    };
                    if chosen {
                        self.run_body(branch, place, &[], out)?;
                        break;
                    }
                }
            }
            "variable" => {
                let name = sheet.required(node, "name")?.to_owned();
                let value = self.value_of(node, place)?;
                place.variables.push((name, value));
            }
            "copy" => self.copy(node, place, out)?,
            "copy-of" => {
                let select = sheet.required(node, "select")?;
                match self.evaluated(select, place)? {
                    Outcome::Nodes(nodes) => {
                        for target in ordered(nodes) {
                            self.copy_whole(target, out)?;
                        }
                    }
                    Outcome::Fragment(text, markup) => out.add_markup(&markup, &text),
                    other => out.add_text(&self.source.string_of(&other), true),
                }
            }
            "element" => {
                let name = self.filled(sheet.required(node, "name")?, place)?;
                check_name(&name)?;
                out.start(&name);
                if let Some(address) = sheet.attribute(node, "namespace") {
                    let address = self.filled(address, place)?;
                    let declared = name.split_once(':').map_or_else(|| "xmlns".to_owned(), |(prefix, _)| format!("xmlns:{prefix}"));
                    out.attribute(&declared, address)?;
                }
                self.run_body(node, place, &[], out)?;
                out.end(&name);
            }
            "attribute" => {
                let name = self.filled(sheet.required(node, "name")?, place)?;
                check_name(&name)?;
                let value = self.fragment(node, place, false)?.text;
                out.attribute(&name, value)?;
            }
            "comment" => {
                let text = self.fragment(node, place, false)?.text;
                out.add_markup(&format!("<!--{}-->", text.replace("--", "- -")), "");
            }
            "processing-instruction" => {
                let name = self.filled(sheet.required(node, "name")?, place)?;
                check_name(&name)?;
                let text = self.fragment(node, place, false)?.text;
                out.add_markup(&format!("<?{name} {}?>", text.replace("?>", "? >")), "");
            }
            "number" => {
                let number = match sheet.attribute(node, "value") {
                    Some(value) => self.source.number_of(&self.evaluated(value, place)?).round(),
                    None => self.place_among_siblings(place.node) as f64,
                };
                out.add_text(&super::number_text(number), true);
            }
            "message" => {
                let text = self.fragment(node, place, false)?.text;
                if sheet.attribute(node, "terminate") == Some("yes") {
                    return Err(failed(format!("the stylesheet stopped with: {text}")));
                }
            }
            "sort" | "with-param" | "param" | "fallback" => {}
            other => return Err(malformed(format!("xsl:{other} is not supported"))),
        }
        Ok(())
    }

    fn place_among_siblings(&self, node: Target) -> usize {
        let Target::Node(id) = node else {
            return 1;
        };
        let name = self.source.element_name(id);
        let siblings = self.source.nodes[id].parent.map(|parent| self.source.nodes[parent].children.as_slice());
        siblings
            .unwrap_or_default()
            .iter()
            .take_while(|sibling| **sibling <= id)
            .filter(|sibling| self.source.element_name(**sibling) == name)
            .count()
    }

    fn copy(&mut self, node: usize, place: &mut Place, out: &mut Output) -> SqlResult<()> {
        let source = self.source;
        match place.node {
            Target::Node(id) => match &source.nodes[id].kind {
                Kind::Element { name, attributes } => {
                    out.start(name);
                    for (name, value) in attributes.iter().filter(|(name, _)| name == "xmlns" || name.starts_with("xmlns:")) {
                        out.attribute(name, value.clone())?;
                    }
                    self.run_body(node, place, &[], out)?;
                    out.end(name);
                    Ok(())
                }
                Kind::Document => self.run_body(node, place, &[], out),
                _ => self.copy_whole(place.node, out),
            },
            Target::Attribute(..) => self.copy_whole(place.node, out),
        }
    }

    fn copy_whole(&self, target: Target, out: &mut Output) -> SqlResult<()> {
        match target {
            Target::Attribute(element, index) => {
                let Some((name, value)) = self.source.attributes_of(element).get(index) else {
                    return Ok(());
                };
                out.attribute(name, value.clone())
            }
            Target::Node(id) => {
                if let Kind::Text(text) = &self.source.nodes[id].kind {
                    out.add_text(text, true);
                    return Ok(());
                }
                let mut markup = String::new();
                self.source.serialize(target, &mut markup);
                let text = match &self.source.nodes[id].kind {
                    Kind::Document | Kind::Element { .. } => self.source.string_value(target),
                    _ => String::new(),
                };
                if matches!(self.source.nodes[id].kind, Kind::Element { .. }) {
                    out.elements += 1;
                }
                out.add_markup(&markup, &text);
                Ok(())
            }
        }
    }
}

fn check_name(name: &str) -> SqlResult<()> {
    let is_name = name.chars().next().is_some_and(super::is_name_start) && name.chars().all(super::is_name_part);
    if is_name { Ok(()) } else { Err(failed(format!("\"{name}\" is not an XML name"))) }
}

/// `document` transformed by `stylesheet`; each of `parameters` is a name and the XPath
/// expression that gives a top-level `xsl:param` its value.
pub(crate) fn transformed(document: &str, stylesheet: &str, parameters: &[(&str, &str)]) -> SqlResult<String> {
    let sheet = Stylesheet::parse(stylesheet)?;
    let source = Document::parse(document, true)
        .map_err(|error| invalid(format!("error parsing XML document: {}", error.message())))?;
    let source = sheet.without_stripped_space(source);
    let mut run = Transformation { sheet: &sheet, source: &source, globals: Vec::new(), depth: 0 };
    let mut place = Place { node: Target::Node(0), position: 1, size: 1, mode: String::new(), variables: Vec::new() }.with_current();
    for node in sheet.document.child_elements(sheet.root) {
        let kind = sheet.instruction(node);
        if !matches!(kind, Some("variable" | "param")) {
            continue;
        }
        let name = sheet.required(node, "name")?;
        let given = parameters.iter().find(|(given, _)| kind == Some("param") && *given == name);
        let value = match given {
            Some((_, expression)) => run.evaluated(expression, &place)?,
            None => run.value_of(node, &mut place)?,
        };
        place.variables.push((name.to_owned(), value));
        run.globals.clone_from(&place.variables);
    }
    let first_name = source.child_elements(0).first().and_then(|root| source.element_name(*root)).map(str::to_owned);
    let mut out = Output { is_html: sheet.method == Some(Method::Html), ..Output::default() };
    run.apply_to(place, &[], &mut out)?;
    out.close_start();
    let looks_like_html = |markup: &str| markup.trim_start().get(..5).is_some_and(|start| start.eq_ignore_ascii_case("<html"));
    let method = sheet.method.unwrap_or(if looks_like_html(&out.markup) && first_name.is_some() { Method::Html } else { Method::Xml });
    Ok(match method {
        Method::Text => out.text,
        Method::Html => format!("{}\n", out.markup),
        Method::Xml if sheet.omits_declaration => format!("{}\n", out.markup),
        Method::Xml => {
            let encoding = sheet.encoding.map_or_else(String::new, |name| format!(" encoding=\"{}\"", escape(&name, true)));
            format!("<?xml version=\"1.0\"{encoding}?>\n{}\n", out.markup)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sheet(body: &str) -> String {
        format!("<xsl:stylesheet version=\"1.0\" xmlns:xsl=\"{NAMESPACE}\">{body}</xsl:stylesheet>")
    }

    const FARM: &str = "<farm><hen age=\"3\">Ada</hen><hen age=\"1\">Bea</hen><cow>Cleo</cow></farm>";

    #[test]
    fn templates_match_by_priority_and_fall_back_to_the_built_in_rules() {
        let made = transformed(
            FARM,
            &sheet(
                "<xsl:output omit-xml-declaration=\"yes\"/>\
                 <xsl:template match=\"farm\"><list><xsl:apply-templates/></list></xsl:template>\
                 <xsl:template match=\"hen\"><h><xsl:value-of select=\"@age\"/></h></xsl:template>\
                 <xsl:template match=\"hen[@age = 1]\"><chick/></xsl:template>",
            ),
            &[],
        );
        assert_eq!(made.unwrap(), "<list><h>3</h><chick/>Cleo</list>\n");
    }

    #[test]
    fn loops_sort_choose_and_fill_attributes() {
        let made = transformed(
            FARM,
            &sheet(
                "<xsl:output omit-xml-declaration=\"yes\"/><xsl:param name=\"least\" select=\"2\"/>\
                 <xsl:template match=\"/\"><r><xsl:for-each select=\"farm/hen\"><xsl:sort select=\"@age\" data-type=\"number\"/>\
                 <b n=\"{position()}-{.}\"><xsl:choose><xsl:when test=\"@age &gt;= $least\">old</xsl:when>\
                 <xsl:otherwise>young</xsl:otherwise></xsl:choose></b></xsl:for-each></r></xsl:template>",
            ),
            &[("least", "3")],
        );
        assert_eq!(made.unwrap(), "<r><b n=\"1-Bea\">young</b><b n=\"2-Ada\">old</b></r>\n");
    }

    #[test]
    fn named_templates_recurse_and_variables_hold_fragments() {
        let made = transformed(
            FARM,
            &sheet(
                "<xsl:output method=\"xml\"/><xsl:template match=\"/\"><xsl:variable name=\"v\"><i>x</i></xsl:variable>\
                 <o><xsl:copy-of select=\"$v\"/><xsl:call-template name=\"down\"><xsl:with-param name=\"n\" select=\"3\"/></xsl:call-template></o>\
                 </xsl:template><xsl:template name=\"down\"><xsl:param name=\"n\"/><xsl:if test=\"$n &gt; 0\"><xsl:value-of select=\"$n\"/>\
                 <xsl:call-template name=\"down\"><xsl:with-param name=\"n\" select=\"$n - 1\"/></xsl:call-template></xsl:if></xsl:template>",
            ),
            &[],
        );
        assert_eq!(made.unwrap(), "<?xml version=\"1.0\"?>\n<o><i>x</i>321</o>\n");
    }

    #[test]
    fn endless_recursion_and_other_files_are_refused() {
        let endless = sheet("<xsl:template match=\"/\" name=\"again\"><xsl:call-template name=\"again\"/></xsl:template>");
        assert!(transformed(FARM, &endless, &[]).unwrap_err().message().contains("deep"));
        let imports = sheet("<xsl:import href=\"/etc/passwd\"/>");
        assert!(transformed(FARM, &imports, &[]).unwrap_err().message().contains("another file"));
    }

    #[test]
    fn numbers_follow_their_pattern() {
        assert_eq!(formatted_number(1_234_567.891, "#,##0.00"), "1,234,567.89");
        assert_eq!(formatted_number(-5.0, "0.0#"), "-5.0");
        assert_eq!(formatted_number(0.256, "0%"), "26%");
        assert_eq!(formatted_number(-3.0, "0;(0)"), "(3)");
    }
}
