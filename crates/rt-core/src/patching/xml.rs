//! A small XML tree that writes files the way .NET does, so generated
//! definitions differ from their base only where something was added.

use quick_xml::events::Event;

use super::Result;

#[derive(Debug, Clone)]
pub enum Node {
    Element(Element),
    Text(String),
    Comment(String),
    /// Processing instruction or document type, without its brackets.
    Pi(String),
    DocType(String),
}

#[derive(Debug, Clone, Default)]
pub struct Element {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
    /// Written as `<a></a>` instead of `<a />` when empty.
    open: bool,
}

impl Element {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    pub fn with(mut self, key: &str, value: impl Into<String>) -> Self {
        self.attrs.push((key.into(), value.into()));
        self
    }

    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.children.push(Node::Text(text.into()));
        self
    }

    pub fn child(mut self, child: Element) -> Self {
        self.children.push(Node::Element(child));
        self
    }

    pub fn attr(&self, key: &str) -> Option<&str> {
        let found = self.attrs.iter().find(|(k, _)| k == key);
        found.map(|(_, v)| v.as_str())
    }

    pub fn elements(&self) -> impl Iterator<Item = &Element> {
        self.children.iter().filter_map(|n| match n {
            Node::Element(e) => Some(e),
            _ => None,
        })
    }

    pub fn elements_mut(&mut self) -> impl Iterator<Item = &mut Element> {
        self.children.iter_mut().filter_map(|n| match n {
            Node::Element(e) => Some(e),
            _ => None,
        })
    }

    pub fn named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> {
        self.elements().filter(move |e| e.name == name)
    }

    pub fn named_mut<'a>(&'a mut self, name: &'a str) -> impl Iterator<Item = &'a mut Element> {
        self.elements_mut().filter(move |e| e.name == name)
    }

    /// Whether there was an element `name` to put `new` in front of.
    pub fn insert_before(&mut self, name: &str, new: Element) -> bool {
        let is_it = |n: &Node| matches!(n, Node::Element(e) if e.name == name);
        let at = self.children.iter().position(is_it);
        if let Some(at) = at {
            self.children.insert(at, Node::Element(new));
        }
        at.is_some()
    }

    /// All text inside, including that of child elements.
    pub fn value(&self) -> String {
        let mut out = String::new();
        for node in &self.children {
            match node {
                Node::Text(t) => out.push_str(t),
                Node::Element(e) => out.push_str(&e.value()),
                _ => {}
            }
        }
        out
    }
}

pub struct Document {
    /// Comments and the document type before the root, and what follows it.
    before: Vec<Node>,
    pub root: Element,
    after: Vec<Node>,
}

/// Decode a definition file. Old ones are not always UTF-8.
fn decode(bytes: &[u8]) -> String {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    match std::str::from_utf8(bytes) {
        Ok(text) => text.into(),
        Err(_) => bytes.iter().map(|b| *b as char).collect(),
    }
}

impl Document {
    pub fn new(root: Element) -> Self {
        Self {
            before: Vec::new(),
            root,
            after: Vec::new(),
        }
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let text = decode(bytes).replace("\r\n", "\n");
        let mut reader = quick_xml::Reader::from_str(&text);
        let bad = |e: &dyn std::fmt::Display| format!("not valid XML: {e}");
        // The first entry collects what is outside the root element.
        let mut stack = vec![Element::default()];
        loop {
            let event = reader.read_event().map_err(|e| bad(&e))?;
            let top = stack.last_mut().unwrap();
            match event {
                Event::Start(e) => stack.push(element(&e, true)?),
                Event::Empty(e) => top.children.push(Node::Element(element(&e, false)?)),
                Event::End(_) => {
                    let mut done = stack.pop().unwrap();
                    drop_blank_text(&mut done);
                    let parent = stack.last_mut().ok_or("not valid XML: extra end tag")?;
                    parent.children.push(Node::Element(done));
                }
                Event::Text(t) => push_text(top, &t),
                Event::CData(t) => push_text(top, &t),
                Event::GeneralRef(r) => {
                    let c = match r.resolve_char_ref().map_err(|e| bad(&e))? {
                        Some(c) => c.to_string(),
                        None => quick_xml::escape::resolve_predefined_entity(&r)
                            .ok_or_else(|| format!("not valid XML: unknown entity &{};", &*r))?
                            .to_string(),
                    };
                    push_text(top, &c);
                }
                Event::Comment(c) => top.children.push(Node::Comment(c.to_string())),
                Event::PI(p) => top.children.push(Node::Pi(p.to_string())),
                Event::DocType(d) => top.children.push(Node::DocType(d.to_string())),
                Event::Decl(_) => {}
                Event::Eof => break,
            }
        }
        if stack.len() != 1 {
            return Err("not valid XML: the file ends too early".into());
        }
        let mut before = stack.pop().unwrap();
        drop_blank_text(&mut before);
        let mut nodes = before.children;
        let is_root = |n: &Node| matches!(n, Node::Element(_));
        let at = nodes.iter().position(is_root).ok_or("no XML element")?;
        let after = nodes.split_off(at + 1);
        let Some(Node::Element(root)) = nodes.pop() else {
            unreachable!()
        };
        Ok(Self {
            before: nodes,
            root,
            after,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = String::from("\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>");
        for node in &self.before {
            write_node(&mut out, node, 0, true);
        }
        write_element(&mut out, &self.root, 0, true);
        for node in &self.after {
            write_node(&mut out, node, 0, true);
        }
        out.replace('\n', "\r\n").into_bytes()
    }
}

fn element(e: &quick_xml::events::BytesStart, open: bool) -> Result<Element> {
    let mut out = Element {
        name: e.name().as_ref().to_string(),
        open,
        ..Element::default()
    };
    for a in e.attributes().with_checks(false) {
        let a = a.map_err(|e| format!("not valid XML: {e}"))?;
        // A line break in an attribute counts as a space.
        let raw = a.value.replace(['\n', '\t'], " ");
        let value = quick_xml::escape::unescape(&raw).map_err(|e| format!("not valid XML: {e}"))?;
        let key = a.key.as_ref().to_string();
        out.attrs.push((key, value.into_owned()));
    }
    Ok(out)
}

fn push_text(to: &mut Element, text: &str) {
    match to.children.last_mut() {
        Some(Node::Text(t)) => t.push_str(text),
        _ => to.children.push(Node::Text(text.into())),
    }
}

/// Indentation is written anew.
fn drop_blank_text(e: &mut Element) {
    let blank = |n: &Node| matches!(n, Node::Text(t) if t.trim_ascii().is_empty());
    e.children.retain(|n| !blank(n));
}

fn indent(out: &mut String, depth: usize) {
    out.push('\n');
    for _ in 0..depth {
        out.push_str("  ");
    }
}

fn write_node(out: &mut String, node: &Node, depth: usize, pretty: bool) {
    if pretty && !matches!(node, Node::Element(_) | Node::Text(_)) {
        indent(out, depth);
    }
    match node {
        Node::Element(e) => write_element(out, e, depth, pretty),
        Node::Text(t) => escape(out, t, false),
        Node::Comment(c) => out.extend(["<!--", c, "-->"]),
        Node::Pi(p) => out.extend(["<?", p, "?>"]),
        Node::DocType(d) => {
            let d = d.trim();
            let subset = if d.ends_with(']') { "" } else { "[]" };
            out.extend(["<!DOCTYPE ", d, subset, ">"]);
        }
    }
}

fn write_element(out: &mut String, e: &Element, depth: usize, mut pretty: bool) {
    if pretty {
        indent(out, depth);
    }
    out.extend(["<", &e.name]);
    for (key, value) in &e.attrs {
        out.extend([" ", key, "=\""]);
        escape(out, value, true);
        out.push('"');
    }
    if e.children.is_empty() && !e.open {
        out.push_str(" />");
        return;
    }
    out.push('>');
    for node in &e.children {
        // Indentation would change the text of a mixed element.
        pretty &= !matches!(node, Node::Text(_));
        write_node(out, node, depth + 1, pretty);
    }
    if pretty && !e.children.is_empty() {
        indent(out, depth);
    }
    out.extend(["</", &e.name, ">"]);
}

fn escape(out: &mut String, text: &str, attribute: bool) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            '\n' if attribute => out.push_str("&#xA;"),
            '\t' if attribute => out.push_str("&#x9;"),
            _ => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_like_dotnet() {
        let source = "<?xml version='1.0'?><!DOCTYPE logger SYSTEM \"logger.dtd\">\n<!--a\r\nb-->\n\
            <logger a='1 &gt; 2'><b></b><c/>\n\n<d>x &amp; y<e/></d><f>\n</f></logger>";
        let doc = Document::parse(source.as_bytes()).unwrap();
        let want = "\u{feff}<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
            <!DOCTYPE logger SYSTEM \"logger.dtd\"[]>\r\n<!--a\r\nb-->\r\n<logger a=\"1 &gt; 2\">\r\n  \
            <b></b>\r\n  <c />\r\n  <d>x &amp; y<e /></d>\r\n  <f></f>\r\n</logger>";
        let bytes = doc.to_bytes();
        assert_eq!(String::from_utf8(bytes.clone()).unwrap(), want);
        assert_eq!(Document::parse(&bytes).unwrap().to_bytes(), bytes);
        assert!(Document::parse(b"<a><b></a>").is_err());
        assert!(Document::parse(b"<a>").is_err());
    }
}
