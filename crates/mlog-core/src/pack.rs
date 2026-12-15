//! Packs: declarative rules for a file format, kept in pack repos outside mlog
//! (`docs/architecture.md`, section 8, and `docs/packs.md`). A pack is a folder with an
//! `mlog-pack.toml`. This module reads packs, finds them on the pack paths, resolves `extends`,
//! and picks the pack for a file.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::findings::Severity;
use crate::highlight::Rule;

/// The pack schema this mlog reads.
pub const SCHEMA_VERSION: u32 = 1;
/// The file a pack folder holds.
pub const PACK_FILE: &str = "mlog-pack.toml";
/// Bytes from the start of a file that `detect.content` is matched against.
pub const DETECT_SAMPLE: usize = 64 * 1024;
/// How deep below a pack path to look for packs.
const SCAN_DEPTH: usize = 4;

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pack {
    pub id: String,
    pub schema_version: u32,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Another pack's id: its rules apply unless this pack sets its own.
    #[serde(default)]
    pub extends: Option<String>,
    #[serde(default)]
    pub min_mlog_version: Option<String>,
    /// A Claude Code skill for files this pack matches (used from M7).
    #[serde(default)]
    pub skill: Option<String>,
    #[serde(default)]
    pub detect: Detect,
    #[serde(default)]
    pub xml: Option<XmlRules>,
    #[serde(default)]
    pub highlighters: Vec<Rule>,
    /// Rules objects must follow (M8). Kept outside `[xml]` so that changing a check doesn't
    /// rebuild the object index.
    #[serde(default)]
    pub checks: Vec<CheckRule>,
    /// Elements left out of attribute names, besides `attributes` (`*` patterns): with
    /// `["wrapper*"]`, `<wrapperX><power>` inside an object is `power`, not `wrapperX.power`.
    #[serde(default)]
    pub attribute_containers: Vec<String>,
    /// Code plugins (`docs/plugins.md`).
    #[serde(default)]
    pub plugins: Vec<PluginDecl>,
    /// Commands to run on the current file, showing their output.
    #[serde(default)]
    pub tools: Vec<ToolDecl>,
    /// Commands that turn a binary format into text (`docs/plugins.md`).
    #[serde(default)]
    pub decoders: Vec<DecoderDecl>,
    /// The folder the pack was read from.
    #[serde(skip)]
    pub dir: PathBuf,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Detect {
    /// File name endings, such as `"xml"` or `"xml.gz"`. Empty: any name.
    #[serde(default)]
    pub extensions: Vec<String>,
    /// A regex that must match the first 64 KiB.
    #[serde(default)]
    pub content: Option<String>,
}

/// How to find objects in XML and name them.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct XmlRules {
    #[serde(default)]
    pub objects: ObjectRules,
    #[serde(default)]
    pub path: PathRules,
    #[serde(default)]
    pub references: Vec<ReferenceRule>,
}

impl Default for XmlRules {
    /// Without a pack: elements with an `id` or `name` attribute are objects.
    fn default() -> Self {
        XmlRules {
            objects: ObjectRules::default(),
            path: PathRules::default(),
            references: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ObjectRules {
    #[serde(rename = "match", default)]
    pub matches: MatchRule,
    #[serde(default)]
    pub class: ClassFrom,
    #[serde(default)]
    pub id: IdFrom,
    #[serde(default)]
    pub class_overrides: Vec<ClassOverride>,
}

/// Which elements are objects.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MatchRule {
    /// Elements with any of these attributes. A single name is also accepted.
    #[serde(default, deserialize_with = "one_or_many")]
    pub has_attribute: Vec<String>,
    /// Elements with these local names, with or without such an attribute: records such as
    /// each `<event>` of a log. One without an id is named by its position among its parent
    /// object's objects of its class, from 1.
    #[serde(default, deserialize_with = "one_or_many")]
    pub element: Vec<String>,
}

impl Default for MatchRule {
    fn default() -> Self {
        MatchRule {
            has_attribute: vec!["id".into(), "name".into()],
            element: Vec::new(),
        }
    }
}

/// Where an object's class comes from. v1: the element's name, without its namespace prefix.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClassFrom {
    pub from: ClassSource,
}

impl Default for ClassFrom {
    fn default() -> Self {
        ClassFrom {
            from: ClassSource::ElementName,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClassSource {
    ElementName,
}

/// Where an object's id comes from: the first of these attributes it has. Defaults to the
/// attributes that make it an object.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct IdFrom {
    #[serde(default)]
    pub from: Option<IdSource>,
    #[serde(default, deserialize_with = "one_or_many")]
    pub name: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IdSource {
    Attribute,
}

/// Objects of one element take their class from the text of a descendant, such as a generic
/// container whose `<type>` child names what it is.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClassOverride {
    /// The element's name, without namespace prefix.
    pub element: String,
    pub class: OverrideClass,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct OverrideClass {
    pub from: OverrideSource,
    /// Element names from the object down to the element whose text is the class, joined by
    /// `/`, without namespace prefixes.
    pub path: String,
    /// Removed from the start of the text, if present.
    #[serde(default)]
    pub strip_prefix: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OverrideSource {
    ChildText,
}

/// How an object's path is written: each component is `format` with `{class}` and `{id}`
/// filled in, joined by `separator`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PathRules {
    pub format: String,
    pub separator: String,
}

impl Default for PathRules {
    fn default() -> Self {
        PathRules {
            format: "{class}={id}".into(),
            separator: ",".into(),
        }
    }
}

/// Elements whose text is the path of another object.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReferenceRule {
    /// Element names (without namespace prefix), with `*` wildcards, such as `"*Ref"`.
    pub elements: Vec<String>,
}

/// A code plugin: a program mlog starts and talks to with JSON-RPC over stdin and stdout
/// (`docs/plugins.md`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PluginDecl {
    pub id: String,
    /// The program and its arguments, run in the pack folder, never through a shell. Relative
    /// paths are relative to the pack folder.
    pub command: Vec<String>,
    /// What it can do, listed here so mlog can offer it without starting it.
    pub analyzers: Vec<AnalyzerDecl>,
    /// The folder of the pack that declared it.
    #[serde(skip)]
    pub dir: PathBuf,
}

/// An analysis a plugin runs over a file, reporting findings.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AnalyzerDecl {
    pub name: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
}

/// A command run on the current file, whose output mlog shows. In `command`, `{file}`,
/// `{line}` (from 1) and `{object}` (a path) are replaced.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolDecl {
    pub id: String,
    pub title: String,
    pub command: Vec<String>,
    #[serde(skip)]
    pub dir: PathBuf,
}

/// A command that turns files of a binary format into text: mlog runs it with `{file}`
/// replaced by the file's path, and shows what it writes to standard output.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DecoderDecl {
    pub id: String,
    /// What the format is, shown when mlog offers to decode a file.
    pub title: String,
    /// File name endings, such as `"frames"` or `"cap.bin"`.
    #[serde(default, deserialize_with = "one_or_many")]
    pub extensions: Vec<String>,
    /// The bytes files start with, in hex (spaces allowed), such as `"46 52 4d 01"`. With
    /// `extensions`, a file must have both.
    #[serde(default)]
    pub magic: Option<String>,
    pub command: Vec<String>,
    #[serde(skip)]
    pub dir: PathBuf,
}

impl DecoderDecl {
    /// The bytes of `magic`, or why it isn't valid hex.
    pub fn magic_bytes(&self) -> Result<Vec<u8>, String> {
        let Some(m) = &self.magic else {
            return Ok(Vec::new());
        };
        let digits: Vec<u8> = m.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        if digits.is_empty() || !digits.len().is_multiple_of(2) {
            return Err(format!("`magic` {m:?} isn't hex bytes"));
        }
        digits
            .chunks(2)
            .map(|pair| {
                std::str::from_utf8(pair)
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    .ok_or_else(|| format!("`magic` {m:?} isn't hex bytes"))
            })
            .collect()
    }

    /// True if this decoder is for `path`, whose first bytes are `sample`.
    pub fn handles(&self, path: &Path, sample: &[u8]) -> bool {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let by_name = self.extensions.is_empty()
            || self
                .extensions
                .iter()
                .any(|ext| name.ends_with(&format!(".{}", ext.to_lowercase())));
        let by_magic = self.magic_bytes().is_ok_and(|m| sample.starts_with(&m));
        let says_something = !self.extensions.is_empty() || self.magic.is_some();
        by_name && by_magic && says_something
    }
}

/// A rule objects of some classes must follow. Each check is one kind: `parent`, `required`,
/// or `attribute` with one of `values`, `range`, `pattern` or `refers_back`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CheckRule {
    /// Names the check in results; a pack that extends another replaces a check by its id.
    pub id: String,
    /// What a violation means, shown with the results.
    #[serde(default)]
    pub title: Option<String>,
    /// Defaults to warning.
    #[serde(default)]
    pub severity: Option<Severity>,
    /// The classes it applies to.
    #[serde(deserialize_with = "one_or_many")]
    pub class: Vec<String>,
    /// The classes an object's parent may have. Objects at the top aren't checked.
    #[serde(default, deserialize_with = "one_or_many")]
    pub parent: Vec<String>,
    /// Attributes every object must have.
    #[serde(default, deserialize_with = "one_or_many")]
    pub required: Vec<String>,
    /// The attribute the next keys are about. An object without it passes.
    #[serde(default)]
    pub attribute: Option<String>,
    /// The values it may have.
    #[serde(default)]
    pub values: Vec<String>,
    /// The numbers it may be, inclusive.
    #[serde(default)]
    pub range: Option<[f64; 2]>,
    /// A regex the whole value must match.
    #[serde(default)]
    pub pattern: Option<String>,
    /// The attribute is a reference, and the object it names must refer back to this object
    /// in its attribute of this name.
    #[serde(default)]
    pub refers_back: Option<String>,
}

impl CheckRule {
    fn problem(&self) -> Option<String> {
        if self.id.trim().is_empty() {
            return Some("`id` is empty".into());
        }
        if self.class.is_empty() {
            return Some("`class` is empty".into());
        }
        let kinds = [
            !self.parent.is_empty(),
            !self.required.is_empty(),
            self.attribute.is_some(),
        ];
        if kinds.iter().filter(|k| **k).count() != 1 {
            return Some("set one of `parent`, `required` or `attribute`".into());
        }
        if self.attribute.is_some() {
            let tests = [
                !self.values.is_empty(),
                self.range.is_some(),
                self.pattern.is_some(),
                self.refers_back.is_some(),
            ];
            if tests.iter().filter(|t| **t).count() != 1 {
                return Some(
                    "with `attribute`, set one of `values`, `range`, `pattern` or `refers_back`"
                        .into(),
                );
            }
        } else if !self.values.is_empty()
            || self.range.is_some()
            || self.pattern.is_some()
            || self.refers_back.is_some()
        {
            return Some("`values`, `range`, `pattern` and `refers_back` need `attribute`".into());
        }
        if let Some([min, max]) = self.range
            && !matches!(
                min.partial_cmp(&max),
                Some(std::cmp::Ordering::Less | std::cmp::Ordering::Equal)
            )
        {
            return Some("`range` is [min, max] with min no more than max".into());
        }
        if let Some(pattern) = &self.pattern
            && let Err(e) = regex::Regex::new(pattern)
        {
            return Some(format!("`pattern` isn't a valid regex: {e}"));
        }
        None
    }
}

fn one_or_many<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match OneOrMany::deserialize(d)? {
        OneOrMany::One(s) => vec![s],
        OneOrMany::Many(v) => v,
    })
}

impl Pack {
    /// Reads `dir/mlog-pack.toml` and checks what can be checked without other packs.
    pub fn load(dir: &Path) -> Result<Pack, String> {
        let file = dir.join(PACK_FILE);
        let text =
            std::fs::read_to_string(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let mut pack: Pack =
            toml::from_str(&text).map_err(|e| format!("{}: {}", file.display(), e.message()))?;
        pack.dir = dir.to_path_buf();
        // Plugins run in the pack's folder, shown to the user when asked to trust them.
        let real = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        for p in &mut pack.plugins {
            p.dir = real.clone();
        }
        for t in &mut pack.tools {
            t.dir = real.clone();
        }
        for d in &mut pack.decoders {
            d.dir = real.clone();
        }
        pack.check()
            .map_err(|e| format!("{}: {e}", file.display()))?;
        Ok(pack)
    }

    fn check(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("`id` is empty".into());
        }
        if self.schema_version != SCHEMA_VERSION {
            return Err(format!(
                "schema_version {} isn't supported (this mlog reads {SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if let Some(content) = &self.detect.content {
            regex::bytes::Regex::new(content)
                .map_err(|e| format!("detect.content isn't a valid regex: {e}"))?;
        }
        if let Some(xml) = &self.xml {
            let m = &xml.objects.matches;
            if m.has_attribute.is_empty() && m.element.is_empty() {
                return Err("xml.objects.match needs has_attribute or element".into());
            }
            if !xml.path.format.contains("{id}") && !xml.path.format.contains("{class}") {
                return Err("xml.path.format needs {class} or {id}".into());
            }
            if xml.path.separator.is_empty() {
                return Err("xml.path.separator is empty".into());
            }
        }
        for (i, rule) in self.highlighters.iter().enumerate() {
            if let Some(problem) = rule.problem() {
                return Err(format!("highlighters[{i}]: {problem}"));
            }
        }
        for (i, check) in self.checks.iter().enumerate() {
            if let Some(problem) = check.problem() {
                return Err(format!("checks[{i}] ({:?}): {problem}", check.id));
            }
            if self.checks[..i].iter().any(|c| c.id == check.id) {
                return Err(format!(
                    "checks[{i}]: another check has the id {:?}",
                    check.id
                ));
            }
        }
        if self
            .attribute_containers
            .iter()
            .any(|c| c.trim().is_empty())
        {
            return Err("attribute_containers: an entry is empty".into());
        }
        let mut analyzers: Vec<&str> = Vec::new();
        for (i, p) in self.plugins.iter().enumerate() {
            if p.id.trim().is_empty() || p.command.is_empty() || p.command[0].trim().is_empty() {
                return Err(format!("plugins[{i}]: `id` and `command` are needed"));
            }
            if p.analyzers.is_empty() {
                return Err(format!("plugins[{i}] ({:?}): list its `analyzers`", p.id));
            }
            for a in &p.analyzers {
                if a.name.trim().is_empty() || a.title.trim().is_empty() {
                    return Err(format!(
                        "plugins[{i}]: an analyzer needs `name` and `title`"
                    ));
                }
                if analyzers.contains(&a.name.as_str()) {
                    return Err(format!(
                        "plugins[{i}]: another analyzer is named {:?}",
                        a.name
                    ));
                }
                analyzers.push(&a.name);
            }
        }
        for (i, t) in self.tools.iter().enumerate() {
            if t.id.trim().is_empty() || t.title.trim().is_empty() || t.command.is_empty() {
                return Err(format!(
                    "tools[{i}]: `id`, `title` and `command` are needed"
                ));
            }
        }
        for (i, d) in self.decoders.iter().enumerate() {
            if d.id.trim().is_empty() || d.title.trim().is_empty() || d.command.is_empty() {
                return Err(format!(
                    "decoders[{i}]: `id`, `title` and `command` are needed"
                ));
            }
            if d.extensions.is_empty() && d.magic.is_none() {
                return Err(format!(
                    "decoders[{i}]: give `extensions` or `magic`, to say which files it decodes"
                ));
            }
            d.magic_bytes().map_err(|e| format!("decoders[{i}]: {e}"))?;
            if !d.command.iter().any(|a| a.contains("{file}")) {
                return Err(format!(
                    "decoders[{i}]: the command needs `{{file}}`, where the file's path goes"
                ));
            }
            let ids = self
                .tools
                .iter()
                .map(|t| &t.id)
                .chain(self.plugins.iter().map(|p| &p.id));
            if ids
                .chain(self.decoders[..i].iter().map(|d| &d.id))
                .any(|id| *id == d.id)
            {
                return Err(format!(
                    "decoders[{i}]: another plugin, tool or decoder is named {:?}",
                    d.id
                ));
            }
        }
        Ok(())
    }

    /// The name to show.
    pub fn title(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }

    /// True if this pack is for `path`, whose first bytes are `sample`.
    pub fn detects(&self, path: &Path, sample: &[u8]) -> bool {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let by_name = self.detect.extensions.is_empty()
            || self
                .detect
                .extensions
                .iter()
                .any(|ext| name.ends_with(&format!(".{}", ext.to_lowercase())));
        let by_content = match &self.detect.content {
            Some(re) => regex::bytes::Regex::new(re).is_ok_and(|re| re.is_match(sample)),
            None => true,
        };
        let says_something = !self.detect.extensions.is_empty() || self.detect.content.is_some();
        by_name && by_content && says_something
    }
}

/// The packs found on the pack paths.
#[derive(Clone, Debug, Default)]
pub struct Packs {
    pub packs: Vec<Pack>,
    /// Packs that couldn't be read, duplicate ids, missing parents.
    pub problems: Vec<String>,
}

impl Packs {
    /// Finds packs under each path, in order. When two packs share an id, the first wins.
    /// `extends` is resolved: a pack gets its parent's rules where it has none of its own,
    /// and its parent's highlighters before its own.
    pub fn discover(paths: &[PathBuf]) -> Packs {
        let mut found = Packs::default();
        for root in paths {
            if !root.exists() {
                continue;
            }
            let mut dirs = Vec::new();
            find_pack_dirs(root, SCAN_DEPTH, &mut dirs);
            dirs.sort();
            for dir in dirs {
                match Pack::load(&dir) {
                    Ok(pack) => {
                        if let Some(first) = found.packs.iter().find(|p| p.id == pack.id) {
                            found.problems.push(format!(
                                "Pack {:?} in {} is ignored: {} has the same id",
                                pack.id,
                                dir.display(),
                                first.dir.display()
                            ));
                        } else {
                            found.packs.push(pack);
                        }
                    }
                    Err(err) => found.problems.push(err),
                }
            }
        }
        found.resolve_extends();
        found
    }

    fn resolve_extends(&mut self) {
        let originals = self.packs.clone();
        for pack in &mut self.packs {
            let mut seen = vec![pack.id.clone()];
            let mut parent_id = pack.extends.clone();
            while let Some(id) = parent_id {
                if seen.contains(&id) {
                    self.problems.push(format!(
                        "Pack {:?}: `extends` goes round in a circle",
                        pack.id
                    ));
                    break;
                }
                let Some(parent) = originals.iter().find(|p| p.id == id) else {
                    self.problems.push(format!(
                        "Pack {:?} extends {id:?}, which wasn't found",
                        pack.id
                    ));
                    break;
                };
                inherit(pack, parent);
                seen.push(id);
                parent_id = parent.extends.clone();
            }
        }
    }

    /// Resolves `extends` for a pack loaded on its own (as with `--pack`), against these
    /// packs, which are already resolved.
    pub fn resolve_with(&self, mut pack: Pack) -> Result<Pack, String> {
        if let Some(id) = pack.extends.clone() {
            let parent =
                self.packs.iter().find(|p| p.id == id).ok_or_else(|| {
                    format!("Pack {:?} extends {id:?}, which wasn't found", pack.id)
                })?;
            inherit(&mut pack, parent);
        }
        Ok(pack)
    }

    /// The pack for a file: of those that detect it, the one that extends the most others
    /// (the most specific), then the first found.
    pub fn for_file(&self, path: &Path, sample: &[u8]) -> Option<&Pack> {
        self.packs
            .iter()
            .filter(|p| p.detects(path, sample))
            .max_by_key(|p| (self.depth(p), std::cmp::Reverse(self.position(p))))
    }

    fn depth(&self, pack: &Pack) -> usize {
        let mut depth = 0;
        let mut parent = pack.extends.as_deref();
        while let Some(id) = parent {
            depth += 1;
            if depth > self.packs.len() {
                break;
            }
            parent = self
                .packs
                .iter()
                .find(|p| p.id == id)
                .and_then(|p| p.extends.as_deref());
        }
        depth
    }

    fn position(&self, pack: &Pack) -> usize {
        self.packs
            .iter()
            .position(|p| p.id == pack.id)
            .unwrap_or(usize::MAX)
    }
}

/// Gives `pack` its parent's rules where it has none, and its parent's highlighters first.
fn inherit(pack: &mut Pack, parent: &Pack) {
    if pack.xml.is_none() {
        pack.xml = parent.xml.clone();
    }
    if pack.detect.extensions.is_empty() && pack.detect.content.is_none() {
        pack.detect = parent.detect.clone();
    }
    let mut highlighters = parent.highlighters.clone();
    highlighters.append(&mut pack.highlighters);
    pack.highlighters = highlighters;
    // The parent's checks first; one of the pack's own replaces the parent's with its id.
    let mut checks = parent.checks.clone();
    for check in std::mem::take(&mut pack.checks) {
        match checks.iter_mut().find(|c| c.id == check.id) {
            Some(slot) => *slot = check,
            None => checks.push(check),
        }
    }
    pack.checks = checks;
    for c in &parent.attribute_containers {
        if !pack.attribute_containers.contains(c) {
            pack.attribute_containers.push(c.clone());
        }
    }
    // Plugins and tools keep the folder they were declared in; the pack's own replace the
    // parent's with the same id.
    for p in &parent.plugins {
        if !pack.plugins.iter().any(|q| q.id == p.id) {
            pack.plugins.push(p.clone());
        }
    }
    for d in &parent.decoders {
        if !pack.decoders.iter().any(|q| q.id == d.id) {
            pack.decoders.push(d.clone());
        }
    }
    for t in &parent.tools {
        if !pack.tools.iter().any(|q| q.id == t.id) {
            pack.tools.push(t.clone());
        }
    }
}

fn find_pack_dirs(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if dir.join(PACK_FILE).is_file() {
        out.push(dir.to_path_buf());
    }
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with('.') {
            continue; // .git and friends
        }
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            find_pack_dirs(&entry.path(), depth - 1, out);
        }
    }
}

/// True if `name` matches `pattern`, where `*` matches any run of characters.
pub fn name_matches(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let (first, last) = (parts[0], parts[parts.len() - 1]);
    if !name.starts_with(first) || !name[first.len()..].ends_with(last) {
        return false;
    }
    if name.len() < first.len() + last.len() {
        return false;
    }
    let mut rest = &name[first.len()..name.len() - last.len()];
    for part in &parts[1..parts.len() - 1] {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_pack(dir: &Path, text: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(PACK_FILE), text).unwrap();
    }

    const INVENTORY: &str = r##"
id = "example-inventory"
schema_version = 1
name = "Example inventory"

[detect]
extensions = ["xml"]
content = '<inventory xmlns="urn:example:inventory"'

[xml.objects]
match = { has_attribute = "id" }
class = { from = "element_name" }
id = { from = "attribute", name = "id" }

[[xml.objects.class_overrides]]
element = "Container"
class = { from = "child_text", path = "type" }

[xml.path]
format = "{class}={id}"
separator = ","

[[xml.references]]
elements = ["*Ref", "reservedBy"]

[[highlighters]]
pattern = "DISABLED"
background = "#6a2020"
"##;

    #[test]
    fn packs_load_extend_and_detect() {
        let root = tempfile::tempdir().unwrap();
        write_pack(&root.path().join("skills/inventory"), INVENTORY);
        write_pack(
            &root.path().join("skills/inventory-plus"),
            r##"
id = "inventory-plus"
schema_version = 1
extends = "example-inventory"
[[highlighters]]
pattern = "anomaly"
foreground = "#ff0000"
"##,
        );
        write_pack(&root.path().join("broken"), "id = 3\n");
        write_pack(
            &root.path().join("zz-dupe"), // found after the original, so ignored
            "id = \"example-inventory\"\nschema_version = 1\n",
        );
        let packs = Packs::discover(&[root.path().to_path_buf()]);
        assert_eq!(packs.packs.len(), 2, "{:?}", packs.problems);
        assert_eq!(packs.problems.len(), 2, "{:?}", packs.problems);

        let plus = packs
            .packs
            .iter()
            .find(|p| p.id == "inventory-plus")
            .unwrap();
        let xml = plus.xml.as_ref().unwrap();
        assert_eq!(xml.objects.matches.has_attribute, ["id"]);
        assert_eq!(xml.objects.class_overrides[0].class.path, "type");
        assert_eq!(xml.references[0].elements, ["*Ref", "reservedBy"]);
        assert_eq!(plus.highlighters.len(), 2);
        assert_eq!(plus.highlighters[0].pattern, "DISABLED");

        let sample = b"<?xml version=\"1.0\"?>\n<inventory xmlns=\"urn:example:inventory\">";
        let chosen = packs.for_file(Path::new("/x/site.xml"), sample).unwrap();
        assert_eq!(chosen.id, "inventory-plus"); // the more specific pack
        assert!(packs.for_file(Path::new("/x/site.log"), sample).is_none());
        assert!(
            packs
                .for_file(Path::new("/x/other.xml"), b"<other/>")
                .is_none()
        );
    }

    #[test]
    fn bad_packs_say_why() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("p");
        write_pack(&dir, "id = \"p\"\nschema_version = 2\n");
        assert!(Pack::load(&dir).unwrap_err().contains("schema_version 2"));
        write_pack(
            &dir,
            "id = \"p\"\nschema_version = 1\n[detect]\ncontent = \"(\"\n",
        );
        assert!(Pack::load(&dir).unwrap_err().contains("regex"));
        write_pack(&dir, "id = \"p\"\nschema_version = 1\nsurprise = 1\n");
        assert!(Pack::load(&dir).unwrap_err().contains("surprise"));
    }

    #[test]
    fn name_patterns() {
        assert!(name_matches("*Ref", "carrierRef"));
        assert!(!name_matches("*Ref", "carrierRefList"));
        assert!(name_matches("*Ref*", "carrierRefList"));
        assert!(name_matches("reservedBy", "reservedBy"));
        assert!(!name_matches("reservedBy", "reserved"));
        assert!(name_matches("a*b*c", "aXbYc"));
        assert!(!name_matches("ab*ba", "aba"));
        assert!(name_matches("*", ""));
    }

    #[test]
    fn checks_are_validated_and_inherited() {
        let dir = tempfile::tempdir().unwrap();
        let base = format!(
            "{INVENTORY}{}",
            r##"
[[checks]]
id = "cell-parent"
class = "Cell"
parent = "Controller"

[[checks]]
id = "bandwidth"
class = ["Cell"]
attribute = "bandwidth"
values = ["20", "40"]
"##
        );
        write_pack(&dir.path().join("base"), &base);
        write_pack(
            &dir.path().join("site"),
            r##"
id = "site-inventory"
schema_version = 1
extends = "example-inventory"

[[checks]]
id = "bandwidth"
class = "Cell"
attribute = "bandwidth"
range = [10, 100]
severity = "error"

[[checks]]
id = "power"
class = "Carrier"
attribute = "txPower"
pattern = "[0-9]+"
"##,
        );
        let packs = Packs::discover(&[dir.path().to_path_buf()]);
        assert!(packs.problems.is_empty(), "{:?}", packs.problems);
        let site = packs
            .packs
            .iter()
            .find(|p| p.id == "site-inventory")
            .unwrap();
        let ids: Vec<&str> = site.checks.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["cell-parent", "bandwidth", "power"]);
        assert_eq!(site.checks[1].range, Some([10.0, 100.0]));
        assert_eq!(site.checks[1].severity, Some(Severity::Error));

        // Broken checks are reported with their position.
        for (body, problem) in [
            (
                "class = \"Cell\"\nparent = \"A\"\nrequired = [\"b\"]",
                "set one of",
            ),
            ("class = \"Cell\"\nattribute = \"a\"", "with `attribute`"),
            (
                "class = \"Cell\"\nattribute = \"a\"\nrange = [5, 1]",
                "min no more",
            ),
            (
                "class = \"Cell\"\nattribute = \"a\"\npattern = \"(\"",
                "valid regex",
            ),
            ("class = \"Cell\"\nvalues = [\"a\"]", "set one of"),
        ] {
            let bad = dir.path().join("bad");
            write_pack(
                &bad,
                &format!("id = \"bad\"\nschema_version = 1\n[[checks]]\nid = \"x\"\n{body}\n"),
            );
            let err = Pack::load(&bad).unwrap_err();
            assert!(err.contains("checks[0]") && err.contains(problem), "{err}");
        }
    }
}
