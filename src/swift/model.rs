//! A `scip-swift` index and the package's files, turned into the same plain model the lints read for Rust.
//!
//! SwiftPM targets are the packages in the tree. Inside a target, directories
//! are the modules: Swift has no per-file module boundary, but a directory is
//! still the unit a reader lists and the place a feature is kept. References
//! between those directories form the cycle the Rust lints call a module cycle.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use crate::Error;
use crate::model::{
    File, FileId, Item, ItemId, ItemKind, Model, NodeId, NodeKind, Reference, Tree, Visibility,
    Wrapper,
};
use crate::scip::{Index, SymbolInformation};
use crate::swift::Workspace;
use crate::swift::source::{Body, Encoding, Source};
use crate::swift::symbol::{Name, first_parameter_type, parse};
use crate::workspace::TargetKind;

pub fn build(index: &Index, workspace: &Workspace) -> Result<Model, Error> {
    let mut builder = Builder::new(workspace)?;
    builder.read_symbols(index)?;
    builder.read_documents(index)?;
    Ok(builder.finish())
}

struct Named<'a> {
    information: &'a SymbolInformation<'a>,
    name: Name,
    file: FileId,
    module: NodeId,
}

struct Builder<'a> {
    workspace: &'a Workspace,
    tree: Tree,
    files: Vec<File>,
    items: Vec<Item>,
    references: Vec<Reference>,
    wrappers: HashMap<ItemId, Wrapper>,
    files_by_path: HashMap<String, FileId>,
    /// Each file's source, read and masked once for both passes over the index.
    sources: HashMap<FileId, Rc<Source>>,
    targets: HashMap<String, NodeId>,
    /// A target's type or free item, by the name Swift resolves.
    items_by_name: HashMap<(String, String), ItemId>,
    /// Every indexed symbol, including synthesized accessors and locals we do not keep.
    symbols: HashMap<String, ItemId>,
    /// The source property each synthesized accessor belongs to.
    accessor_properties: HashMap<ItemId, ItemId>,
    kinds: HashMap<String, u64>,
    /// Structs and enums, whose instances are copied.
    value_types: HashSet<ItemId>,
    /// Protocols and interfaces, whose members have no storage.
    abstract_types: HashSet<ItemId>,
    /// Fields declared `let`, which no code can assign.
    immutable_fields: HashSet<ItemId>,
    /// Fields whose setter is restricted with `private(set)` and the like.
    read_only_fields: HashSet<ItemId>,
    /// Structs whose fields are a `Codable` schema, read as plain values.
    serde_types: HashSet<ItemId>,
    /// Classes annotated `@Observable`, whose properties views bind and write.
    observable_types: HashSet<ItemId>,
}

impl<'a> Builder<'a> {
    fn new(workspace: &'a Workspace) -> Result<Builder<'a>, Error> {
        let mut tree = Tree::new();
        let mut targets = HashMap::new();
        let mut files = Vec::new();
        let mut files_by_path = HashMap::new();
        for target in &workspace.targets {
            let package = tree.child(tree.root(), NodeKind::Package, &target.name);
            if target.test {
                tree.set_test(package, true);
            }
            targets.insert(target.name.clone(), package);
            for source in &target.sources {
                let path = join(&target.directory, source);
                let module = directory_module(&mut tree, package, parent(source));
                let text = std::fs::read_to_string(workspace.root.join(&path)).map_err(|e| {
                    Error::new(format!("{}: {e}", workspace.root.join(&path).display()))
                })?;
                let file = FileId::new(files.len());
                files_by_path.insert(path.clone(), file);
                files.push(File {
                    path,
                    module,
                    test: target.test,
                    target: Some(if target.test {
                        TargetKind::Test
                    } else {
                        TargetKind::Library
                    }),
                    lines: text.lines().count(),
                });
            }
        }
        Ok(Builder {
            workspace,
            tree,
            files,
            items: Vec::new(),
            references: Vec::new(),
            wrappers: HashMap::new(),
            files_by_path,
            sources: HashMap::new(),
            targets,
            items_by_name: HashMap::new(),
            symbols: HashMap::new(),
            accessor_properties: HashMap::new(),
            kinds: HashMap::new(),
            value_types: HashSet::new(),
            abstract_types: HashSet::new(),
            immutable_fields: HashSet::new(),
            read_only_fields: HashSet::new(),
            serde_types: HashSet::new(),
            observable_types: HashSet::new(),
        })
    }

    fn read_symbols(&mut self, index: &Index) -> Result<(), Error> {
        let mut named = Vec::new();
        let mut let_symbols = HashSet::new();
        let mut guarded_symbols = HashSet::new();
        let mut codable_symbols = HashSet::new();
        let mut observable_symbols = HashSet::new();
        for document in &index.documents {
            let Some(&file) = self.files_by_path.get(&*document.path) else {
                continue;
            };
            let module = self.files[file.index()].module;
            let text = std::fs::read_to_string(self.workspace.root.join(&*document.path)).map_err(
                |e| {
                    Error::new(format!(
                        "{}: {e}",
                        self.workspace.root.join(&*document.path).display()
                    ))
                },
            )?;
            let source = Rc::new(Source::with_encoding(
                text,
                Encoding::from_scip(document.position_encoding),
            ));
            let mut definitions: HashMap<&str, Vec<crate::scip::Range>> = HashMap::new();
            for occurrence in &document.occurrences {
                if occurrence.definition {
                    definitions
                        .entry(occurrence.symbol)
                        .or_default()
                        .push(occurrence.range);
                    if source.declares_let(occurrence.range) {
                        let_symbols.insert(occurrence.symbol.to_owned());
                    }
                    if source.declares_private_set(occurrence.range) {
                        guarded_symbols.insert(occurrence.symbol.to_owned());
                    }
                }
            }
            // Parsing a symbol allocates its module and every part of its
            // path. Both passes below need the same parse, so keep it once.
            let parsed: Vec<_> = document
                .symbols
                .iter()
                .filter_map(|information| {
                    let name = parse(information.symbol, information.display_name)?;
                    if !self.targets.contains_key(&name.module) {
                        return None;
                    }
                    let written = name.path.last()?.clone();
                    let definition = definitions.get(information.symbol).and_then(|ranges| {
                        ranges
                            .iter()
                            .copied()
                            .find(|&range| source.spells(range, &written))
                    });
                    Some((information, name, definition))
                })
                .collect();
            let mut source_backed = HashSet::new();
            for (_, name, definition) in &parsed {
                if definition.is_some() {
                    source_backed.insert(name.item());
                }
            }
            for (information, name, definition) in parsed {
                if definition.is_none()
                    && !(is_accessor(information.kind) && source_backed.contains(&name.item()))
                {
                    continue;
                }
                // Only a type can carry conformances or @Observable. Read its
                // declaration once here, instead of scanning 500 bytes at
                // every definition in the document.
                if is_type(information.kind)
                    && let Some(range) = definition
                {
                    if source.conforms_to_codable(range) {
                        codable_symbols.insert(information.symbol.to_owned());
                    }
                    if source.is_observable(range) {
                        observable_symbols.insert(information.symbol.to_owned());
                    }
                }
                named.push(Named {
                    information,
                    name,
                    file,
                    module,
                });
            }
            self.sources.insert(file, source);
        }
        // A nested type is placed after its outer type, whichever document
        // either was declared in.
        named.sort_by_key(|named| {
            (
                !is_type(named.information.kind),
                named.name.path.len(),
                named.name.module.clone(),
                named.name.path.clone(),
            )
        });
        for named in &named {
            if is_type(named.information.kind) {
                self.add_type(named);
            }
        }
        for named in &named {
            if !is_type(named.information.kind) && !is_accessor(named.information.kind) {
                self.add_item(named);
            }
        }
        for named in &named {
            if is_accessor(named.information.kind) {
                self.add_accessor(named);
            }
        }
        for symbol in let_symbols {
            let Some(&item) = self.symbols.get(&symbol) else {
                continue;
            };
            if self.items[item.index()].kind == ItemKind::Field {
                self.immutable_fields.insert(item);
            }
        }
        for symbol in guarded_symbols {
            let Some(&item) = self.symbols.get(&symbol) else {
                continue;
            };
            if self.items[item.index()].kind == ItemKind::Field {
                self.read_only_fields.insert(item);
            }
        }
        for symbol in codable_symbols {
            let Some(&item) = self.symbols.get(&symbol) else {
                continue;
            };
            if self.items[item.index()].kind == ItemKind::Type && self.value_types.contains(&item) {
                self.serde_types.insert(item);
            }
        }
        for symbol in observable_symbols {
            let Some(&item) = self.symbols.get(&symbol) else {
                continue;
            };
            if self.items[item.index()].kind == ItemKind::Type
                && self.kinds.get(&symbol) == Some(&KIND_CLASS)
            {
                self.observable_types.insert(item);
            }
        }
        Ok(())
    }

    fn add_type(&mut self, named: &Named) {
        let parent = named
            .name
            .parent()
            .and_then(|parent| self.item(&named.name.module, &parent));
        let id = self.push(named, ItemKind::Type, parent, false);
        self.items_by_name
            .insert((named.name.module.clone(), named.name.item()), id);
        self.symbols.insert(named.information.symbol.to_owned(), id);
        self.kinds
            .insert(named.information.symbol.to_owned(), named.information.kind);
        if matches!(named.information.kind, KIND_STRUCT | KIND_ENUM) {
            self.value_types.insert(id);
        }
        if matches!(
            named.information.kind,
            KIND_INTERFACE | KIND_PROTOCOL | KIND_TRAIT
        ) {
            self.abstract_types.insert(id);
        }
    }

    fn add_item(&mut self, named: &Named) {
        let parent = named
            .name
            .parent()
            .and_then(|parent| self.item(&named.name.module, &parent));
        let kind = item_kind(named.information.kind);
        if kind == ItemKind::Other {
            return;
        }
        // A member of a type the package does not define is outside this model.
        if named.name.path.len() > 1 && parent.is_none() {
            return;
        }
        let takes_self = kind == ItemKind::Function
            && parent.is_some()
            && !named.name.is_static
            && !matches!(
                named.information.kind,
                KIND_CONSTRUCTOR | KIND_STATIC_METHOD
            );
        let id = self.push(named, kind, parent, takes_self);
        if parent.is_none() && kind == ItemKind::Function {
            let worked_on = first_parameter_type(named.information.display_name)
                .and_then(|written| self.type_named(&named.name.module, &written));
            self.items[id.index()].first_param_type = worked_on;
        }
        self.items_by_name
            .insert((named.name.module.clone(), named.name.item()), id);
        self.symbols.insert(named.information.symbol.to_owned(), id);
        self.kinds
            .insert(named.information.symbol.to_owned(), named.information.kind);
    }

    fn add_accessor(&mut self, named: &Named) {
        let Some(property) = self.item(&named.name.module, &named.name.item()) else {
            return;
        };
        if self.items[property.index()].kind != ItemKind::Field {
            return;
        }
        let parent = self.items[property.index()].parent;
        let takes_self = parent.is_some() && !named.name.is_static;
        let accessor = if named.information.kind == KIND_SETTER {
            "setter"
        } else {
            "getter"
        };
        let mut named = Named {
            information: named.information,
            name: named.name.clone(),
            file: named.file,
            module: named.module,
        };
        named.name.path.push(accessor.to_owned());
        let id = self.push(&named, ItemKind::Function, parent, takes_self);
        self.accessor_properties.insert(id, property);
        self.symbols.insert(named.information.symbol.to_owned(), id);
        self.kinds
            .insert(named.information.symbol.to_owned(), named.information.kind);
        self.wrappers.insert(
            id,
            Wrapper::Accessor {
                lent: vec![property],
                copied: Vec::new(),
                to_read: named.information.kind == KIND_GETTER,
                whole: false,
            },
        );
    }

    fn push(
        &mut self,
        named: &Named,
        kind: ItemKind,
        parent: Option<ItemId>,
        takes_self: bool,
    ) -> ItemId {
        let trait_impl = named
            .information
            .relationships
            .iter()
            .any(|relationship| relationship.implementation);
        self.items.push(Item {
            name: named.name.item(),
            owner: named.module,
            module: None,
            file: Some(named.file),
            line: 0,
            kind,
            parent,
            first_param_type: None,
            visibility: Visibility::Private,
            trait_impl,
            takes_self,
            is_unsafe: false,
            extern_abi: false,
            holds_nothing: false,
            metrics: None,
        });
        ItemId::new(self.items.len() - 1)
    }

    fn item(&self, module: &str, name: &str) -> Option<ItemId> {
        self.items_by_name
            .get(&(module.to_owned(), name.to_owned()))
            .copied()
    }

    /// The type an index spells, found in this package: `App.Queue`, or
    /// `App.Model.Nested` for a type inside a type. A name the index did not
    /// qualify is looked for in the module that declared it.
    fn type_named(&self, module: &str, written: &str) -> Option<ItemId> {
        let (module, path) = written
            .split_once('.')
            .map_or((module, written), |(qualifier, path)| (qualifier, path));
        let parts: Vec<&str> = path
            .split('.')
            .map(|part| part.trim_matches('`'))
            .filter(|part| !part.is_empty())
            .collect();
        (1..=parts.len()).rev().find_map(|depth| {
            let item = parts[..depth].join("::");
            self.items_by_name.get(&(module.to_owned(), item)).copied()
        })
    }

    fn read_documents(&mut self, index: &Index) -> Result<(), Error> {
        for document in &index.documents {
            let Some(&file) = self.files_by_path.get(&*document.path) else {
                continue;
            };
            let Some(source) = self.sources.get(&file).cloned() else {
                continue;
            };
            let mut definitions: Vec<(
                usize,
                ItemId,
                crate::scip::Range,
                Option<crate::scip::Range>,
            )> = document
                .occurrences
                .iter()
                .filter(|occurrence| occurrence.definition)
                .filter_map(|occurrence| {
                    let item = *self.symbols.get(occurrence.symbol)?;
                    let start = source.offset(occurrence.range.start)?;
                    Some((start, item, occurrence.range, occurrence.enclosing))
                })
                .collect();
            // scip-swift can point a property accessor's definition at its expression. Use the
            // source property's declaration so the accessor body includes the whole expression.
            let accessor_ranges: Vec<_> = definitions
                .iter()
                .filter_map(|&(_, item, _, _)| {
                    let property = *self.accessor_properties.get(&item)?;
                    let (start, _, range, enclosing) = definitions
                        .iter()
                        .find(|(_, defined, _, _)| *defined == property)?;
                    Some((item, *start, *range, *enclosing))
                })
                .collect();
            for (item, start, range, enclosing) in accessor_ranges {
                if let Some(definition) = definitions
                    .iter_mut()
                    .find(|(_, defined, _, _)| *defined == item)
                {
                    *definition = (start, item, range, enclosing);
                }
            }
            definitions.sort_by_key(|(start, _, _, _)| *start);
            // Sorted starts make the next declaration's start the limit: one
            // reverse pass instead of a forward scan for every definition.
            let mut limits = vec![source.len(); definitions.len()];
            let mut next_start = source.len();
            for index in (0..definitions.len()).rev() {
                if index + 1 < definitions.len() && definitions[index + 1].0 > definitions[index].0 {
                    next_start = definitions[index + 1].0;
                }
                limits[index] = next_start;
            }
            let mut bodies = Vec::new();
            for (index, (_, item, range, enclosing)) in definitions.iter().enumerate() {
                let model_item = &self.items[item.index()];
                if !matches!(model_item.kind, ItemKind::Type | ItemKind::Function) {
                    continue;
                }
                let limit = limits[index];
                // The declaration's braces or expression are the reliable body. An indexer's enclosing
                // range can cover only the expression, leaving its first name outside the range.
                let body = source.body_after(*range, limit).or_else(|| {
                    enclosing
                        .and_then(|enclosing| source.range(enclosing))
                        .map(|range| Body { range })
                });
                if let Some(body) = body {
                    bodies.push((body, item.index()));
                }
            }
            let module = self.files[file.index()].module;
            for occurrence in &document.occurrences {
                if occurrence.definition {
                    continue;
                }
                let Some(&item) = self.symbols.get(occurrence.symbol) else {
                    continue;
                };
                let Some(range) = source.range(occurrence.range) else {
                    continue;
                };
                let kind = self.kinds.get(occurrence.symbol).copied().unwrap_or(0);
                if is_accessor(kind) || matches!(kind, KIND_PROPERTY | KIND_STATIC_PROPERTY) {
                    let name = &self.items[item.index()].name;
                    let property = name
                        .strip_suffix("::getter")
                        .or_else(|| name.strip_suffix("::setter"))
                        .unwrap_or(name);
                    let written = property.rsplit("::").next().unwrap_or(property);
                    // Observation's macro can point an accessor at the type or attribute instead of a source use.
                    if !source.spells_use(occurrence.range, written) {
                        continue;
                    }
                }
                let property = self.accessor_properties.get(&item).copied().unwrap_or(item);
                let model_item = &self.items[property.index()];
                let requirement = model_item
                    .parent
                    .is_some_and(|parent| self.abstract_types.contains(&parent));
                // `let`, `private(set)` and a protocol requirement cannot be
                // mutated from outside, so reading them is a value copy.
                let read_only = requirement
                    || self.immutable_fields.contains(&property)
                    || self.read_only_fields.contains(&property);
                // The index marks a mutating call or subscript assignment on a
                // property as a write of it, so a write is the only mutation.
                let mutates = occurrence.write;
                let field_like = matches!(
                    kind,
                    KIND_FIELD
                        | KIND_GETTER
                        | KIND_PROPERTY
                        | KIND_STATIC_FIELD
                        | KIND_STATIC_PROPERTY
                );
                let copies =
                    read_only || (!mutates && (!field_like || source.only_reads(occurrence.range)));
                let test = self.files[file.index()].test || occurrence.test;
                self.references.push(Reference {
                    file,
                    line: occurrence.range.start.line + 1,
                    from: module,
                    holder: source.holder(&bodies, range.start).map(ItemId::new),
                    item,
                    copies,
                    mutates,
                    test,
                });
            }
        }
        Ok(())
    }

    fn finish(self) -> Model {
        Model {
            language: crate::model::Language::Swift,
            tree: self.tree,
            files: self.files,
            items: self.items,
            references: self.references,
            wrappers: self.wrappers,
            glob_reexports: Vec::new(),
            module_reexports: Vec::new(),
            crate_deps: Vec::new(),
            layers: Vec::new(),
            serde_types: self.serde_types,
            value_types: self.value_types,
            abstract_types: self.abstract_types,
            observable_types: self.observable_types,
            traits: Default::default(),
            trait_impls: Default::default(),
            // Read from the package's git, which the index knows nothing of.
            history: Vec::new(),
        }
    }
}

fn directory_module(tree: &mut Tree, package: NodeId, directory: &str) -> NodeId {
    if directory.is_empty() {
        return package;
    }
    // A directory with source files is a module. Directories that only group
    // other modules are namespaces, not interfaces of their own; keeping them
    // out of the graph avoids reporting cycles and shallow interfaces for an
    // organizational folder that contains no implementation.
    tree.child(package, NodeKind::Module, &directory.replace('/', "::"))
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn join(directory: &str, source: &str) -> String {
    if directory.is_empty() {
        source.to_owned()
    } else {
        format!("{directory}/{source}")
    }
}

const KIND_CLASS: u64 = 7;
const KIND_CONSTRUCTOR: u64 = 9;
const KIND_ENUM: u64 = 11;
const KIND_ENUM_MEMBER: u64 = 12;
const KIND_FIELD: u64 = 15;
const KIND_FUNCTION: u64 = 17;
const KIND_GETTER: u64 = 18;
const KIND_INTERFACE: u64 = 21;
const KIND_METHOD: u64 = 26;
const KIND_PROPERTY: u64 = 41;
const KIND_PROTOCOL: u64 = 42;
const KIND_SUBSCRIPT: u64 = 47;
const KIND_SETTER: u64 = 45;
const KIND_STRUCT: u64 = 49;
const KIND_TRAIT: u64 = 53;
const KIND_TYPE_ALIAS: u64 = 55;
const KIND_ABSTRACT_METHOD: u64 = 66;
const KIND_TRAIT_METHOD: u64 = 70;
const KIND_ACCESSOR: u64 = 72;
const KIND_STATIC_FIELD: u64 = 79;
const KIND_STATIC_METHOD: u64 = 80;
const KIND_STATIC_PROPERTY: u64 = 81;
const KIND_STATIC_VARIABLE: u64 = 82;
const KIND_VARIABLE: u64 = 61;

fn is_type(kind: u64) -> bool {
    matches!(
        kind,
        KIND_CLASS
            | KIND_ENUM
            | KIND_INTERFACE
            | KIND_STRUCT
            | KIND_TRAIT
            | KIND_PROTOCOL
            | KIND_TYPE_ALIAS
    )
}

fn is_accessor(kind: u64) -> bool {
    matches!(kind, KIND_GETTER | KIND_SETTER | KIND_ACCESSOR)
}

fn item_kind(kind: u64) -> ItemKind {
    match kind {
        KIND_FIELD | KIND_PROPERTY | KIND_STATIC_FIELD | KIND_STATIC_PROPERTY => ItemKind::Field,
        KIND_ENUM_MEMBER => ItemKind::Variant,
        KIND_FUNCTION | KIND_METHOD | KIND_CONSTRUCTOR | KIND_ABSTRACT_METHOD
        | KIND_TRAIT_METHOD | KIND_GETTER | KIND_SETTER | KIND_ACCESSOR | KIND_STATIC_METHOD
        | KIND_SUBSCRIPT => ItemKind::Function,
        8 | KIND_STATIC_VARIABLE | KIND_VARIABLE => ItemKind::Constant,
        _ => ItemKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lint;
    use crate::scip::{Document, Occurrence, Position};
    use crate::swift::workspace::Target;
    use std::borrow::Cow;

    const QUEUE: &str = "struct Queue {\n    var items: [Int] = []\n    let limit: Int\n    func push(_ value: Int) { items.append(value) }\n    func count() -> Int { items.count }\n}\n";
    const POLICY: &str = "func admit(_ queue: Queue) {\n    queue.items.append(1)\n}\n";

    fn at(text: &str, needle: &str) -> crate::scip::Range {
        let start = text.find(needle).unwrap();
        let line = text[..start].bytes().filter(|&byte| byte == b'\n').count() as u32;
        let column = (start - text[..start].rfind('\n').map_or(0, |at| at + 1)) as u32;
        crate::scip::Range {
            start: Position { line, column },
            end: Position {
                line,
                column: column + needle.len() as u32,
            },
        }
    }

    fn at_nth(text: &str, needle: &str, nth: usize) -> crate::scip::Range {
        let start = text.match_indices(needle).nth(nth).unwrap().0;
        let line = text[..start].bytes().filter(|&byte| byte == b'\n').count() as u32;
        let column = (start - text[..start].rfind('\n').map_or(0, |at| at + 1)) as u32;
        crate::scip::Range {
            start: Position { line, column },
            end: Position {
                line,
                column: column + needle.len() as u32,
            },
        }
    }

    fn symbol(
        symbol: &'static str,
        display: &'static str,
        kind: u64,
    ) -> SymbolInformation<'static> {
        SymbolInformation {
            symbol,
            kind,
            signature: "",
            display_name: display,
            enclosing_symbol: "",
            relationships: Vec::new(),
        }
    }

    fn occurrence(
        symbol: &'static str,
        range: crate::scip::Range,
        definition: bool,
    ) -> Occurrence<'static> {
        Occurrence {
            symbol,
            range,
            definition,
            write: false,
            test: false,
            enclosing: None,
        }
    }

    fn writing(symbol: &'static str, range: crate::scip::Range) -> Occurrence<'static> {
        Occurrence {
            write: true,
            ..occurrence(symbol, range, false)
        }
    }

    #[test]
    fn grouping_directories_are_namespaces_not_modules() {
        let mut tree = Tree::new();
        let package = tree.child(tree.root(), NodeKind::Package, "App");
        let module = directory_module(&mut tree, package, "Features/Audio/ML");
        assert_eq!(tree.parent(module), Some(package));
        assert_eq!(tree.display(module), "App::Features::Audio::ML");
    }

    fn queue_document(policy: &str) -> Index<'static> {
        let items = "scip-swift swiftpm App . Queue#items.";
        let items_getter = "scip-swift swiftpm App . Queue#items().";
        let limit = "scip-swift swiftpm App . Queue#limit.";
        let push = "scip-swift swiftpm App . Queue#push().";
        let count = "scip-swift swiftpm App . Queue#count().";
        let admit = "scip-swift swiftpm App . admit().";
        let queue = Document {
            path: Cow::Borrowed("Sources/App/Model/Queue.swift"),
            position_encoding: 1,
            symbols: vec![
                symbol("scip-swift swiftpm App . Queue#", "App.Queue", KIND_STRUCT),
                symbol(items, "App.Queue.items : [Swift.Int]", KIND_PROPERTY),
                symbol(limit, "App.Queue.limit : Swift.Int", KIND_PROPERTY),
                symbol(push, "App.Queue.push(_: Swift.Int) -> ()", KIND_METHOD),
                symbol(count, "App.Queue.count() -> Swift.Int", KIND_METHOD),
                symbol(
                    items_getter,
                    "App.Queue.items.getter : [Swift.Int]",
                    KIND_GETTER,
                ),
            ],
            occurrences: vec![
                occurrence("scip-swift swiftpm App . Queue#", at(QUEUE, "Queue"), true),
                occurrence(items, at(QUEUE, "items"), true),
                occurrence(limit, at(QUEUE, "limit"), true),
                occurrence(push, at(QUEUE, "push"), true),
                occurrence(count, at(QUEUE, "count"), true),
                occurrence(items_getter, at_nth(QUEUE, "items", 1), false),
                occurrence(items_getter, at_nth(QUEUE, "items", 2), false),
            ],
        };
        let policy = Document {
            path: Cow::Borrowed("Sources/App/Policy/Admit.swift"),
            position_encoding: 1,
            symbols: vec![symbol(
                admit,
                "App.admit(_: App.Queue) -> ()",
                KIND_FUNCTION,
            )],
            occurrences: vec![
                occurrence(admit, at(policy, "admit"), true),
                occurrence(items_getter, at(policy, "queue.items"), false),
            ],
        };
        Index {
            documents: vec![queue, policy],
        }
    }

    fn workspace(test: &str) -> (Workspace, std::path::PathBuf) {
        workspace_files(
            test,
            &[("Model/Queue.swift", QUEUE), ("Policy/Admit.swift", POLICY)],
        )
    }

    fn workspace_files(test: &str, files: &[(&str, &str)]) -> (Workspace, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("deslop-swift-{}-{test}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (path, text) in files {
            let full = root.join("Sources/App").join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, text).unwrap();
        }
        let workspace = Workspace {
            root: root.clone(),
            targets: vec![Target {
                name: "App".to_owned(),
                directory: "Sources/App".to_owned(),
                sources: files.iter().map(|(path, _)| (*path).to_owned()).collect(),
                test: false,
            }],
        };
        (workspace, root)
    }

    fn keys(model: &Model) -> Vec<String> {
        lint::check(model, Some(model.tree.root()))
            .into_iter()
            .map(|diagnostic| format!("{} {}", diagnostic.lint.name(), diagnostic.key))
            .collect()
    }

    #[test]
    fn a_swift_property_reached_through_its_getter_leaks_but_a_read_does_not() {
        let (workspace, root) = workspace("leak");
        let model = build(&queue_document(POLICY), &workspace).unwrap();
        assert_eq!(
            keys(&model),
            ["field-leak App::Model::Queue::items"],
            "push and count work on the type's own field; admit reaches through it"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn moving_the_work_into_the_type_removes_the_leak() {
        let policy = "func admit(_ queue: Queue) {\n    queue.push(1)\n}\n";
        let (workspace, root) = workspace("fixed");
        std::fs::write(root.join("Sources/App/Policy/Admit.swift"), policy).unwrap();
        let mut index = queue_document(POLICY);
        let push = "scip-swift swiftpm App . Queue#push().";
        let last = index.documents[1].occurrences.last_mut().unwrap();
        last.symbol = push;
        last.range = at(policy, "queue.push");
        let model = build(&index, &workspace).unwrap();
        assert_eq!(keys(&model), Vec::<String>::new());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_private_set_property_is_a_copy_when_reached_through_outside() {
        const QUEUE: &str = "final class Queue {\n    private(set) var items: [Int] = []\n    var limit = 0\n\n    func push(_ value: Int) {\n        items.append(value)\n    }\n}\n";
        const ADMIT: &str = "func admit(_ queue: Queue) {\n    queue.items.append(1)\n}\n";
        let (workspace, root) = workspace_files(
            "private-set",
            &[("Model/Queue.swift", QUEUE), ("Policy/Admit.swift", ADMIT)],
        );
        let queue = "scip-swift swiftpm App . Queue#";
        let items = "scip-swift swiftpm App . Queue#items.";
        let limit = "scip-swift swiftpm App . Queue#limit.";
        let push = "scip-swift swiftpm App . Queue#push().";
        let admit = "scip-swift swiftpm App . admit().";
        let index = Index {
            documents: vec![
                Document {
                    path: Cow::Borrowed("Sources/App/Model/Queue.swift"),
                    position_encoding: 1,
                    symbols: vec![
                        symbol(queue, "App.Queue", KIND_CLASS),
                        symbol(items, "App.Queue.items : [Swift.Int]", KIND_PROPERTY),
                        symbol(limit, "App.Queue.limit : Swift.Int", KIND_PROPERTY),
                        symbol(push, "App.Queue.push(_: Swift.Int)", KIND_METHOD),
                    ],
                    occurrences: vec![
                        occurrence(queue, at(QUEUE, "Queue"), true),
                        occurrence(items, at(QUEUE, "items"), true),
                        occurrence(limit, at(QUEUE, "limit"), true),
                        occurrence(push, at(QUEUE, "push"), true),
                        occurrence(items, at_nth(QUEUE, "items", 1), false),
                    ],
                },
                Document {
                    path: Cow::Borrowed("Sources/App/Policy/Admit.swift"),
                    position_encoding: 1,
                    symbols: vec![symbol(
                        admit,
                        "App.admit(_: App.Queue) -> ()",
                        KIND_FUNCTION,
                    )],
                    occurrences: vec![
                        occurrence(admit, at(ADMIT, "admit"), true),
                        occurrence(items, at(ADMIT, "items"), false),
                    ],
                },
            ],
        };
        let model = build(&index, &workspace).unwrap();
        assert_eq!(keys(&model), Vec::<String>::new());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_codable_structs_fields_are_a_schema_read_as_values() {
        const CONFIG: &str = "struct Config: Codable {\n    var values: [Int] = []\n    private var hidden = 0\n\n    func doubled() -> Int { values.count + hidden }\n}\n";
        const READS: &str = "func reads(_ config: Config) {\n    config.values.contains(0)\n}\n";
        let (workspace, root) = workspace_files(
            "codable",
            &[
                ("Model/Config.swift", CONFIG),
                ("Policy/Reads.swift", READS),
            ],
        );
        let config = "scip-swift swiftpm App . Config#";
        let values = "scip-swift swiftpm App . Config#values.";
        let hidden = "scip-swift swiftpm App . Config#hidden.";
        let doubled = "scip-swift swiftpm App . Config#doubled().";
        let reads = "scip-swift swiftpm App . reads().";
        let index = Index {
            documents: vec![
                Document {
                    path: Cow::Borrowed("Sources/App/Model/Config.swift"),
                    position_encoding: 1,
                    symbols: vec![
                        symbol(config, "App.Config", KIND_STRUCT),
                        symbol(values, "App.Config.values : [Swift.Int]", KIND_PROPERTY),
                        symbol(hidden, "App.Config.hidden : Swift.Int", KIND_PROPERTY),
                        symbol(doubled, "App.Config.doubled() -> Swift.Int", KIND_METHOD),
                    ],
                    occurrences: vec![
                        occurrence(config, at(CONFIG, "Config"), true),
                        occurrence(values, at(CONFIG, "values"), true),
                        occurrence(hidden, at(CONFIG, "hidden"), true),
                        occurrence(doubled, at(CONFIG, "doubled"), true),
                        occurrence(values, at_nth(CONFIG, "values", 1), false),
                        occurrence(hidden, at_nth(CONFIG, "hidden", 1), false),
                    ],
                },
                Document {
                    path: Cow::Borrowed("Sources/App/Policy/Reads.swift"),
                    position_encoding: 1,
                    symbols: vec![symbol(
                        reads,
                        "App.reads(_: App.Config) -> ()",
                        KIND_FUNCTION,
                    )],
                    occurrences: vec![
                        occurrence(reads, at(READS, "reads"), true),
                        occurrence(values, at(READS, "values"), false),
                    ],
                },
            ],
        };
        let model = build(&index, &workspace).unwrap();
        let config = model
            .items
            .iter()
            .position(|item| item.name == "Config")
            .unwrap();
        assert!(model.serde_types.contains(&ItemId::new(config)));
        assert_eq!(keys(&model), Vec::<String>::new());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_observable_stores_property_is_not_a_field_leak() {
        const STORE: &str = "@Observable final class Store {\n    var value = 0\n    private var hidden = 0\n\n    func peek() -> Int { hidden }\n}\n";
        const WRITE: &str = "func write(_ store: Store) {\n    store.value = 1\n}\n";
        let (workspace, root) = workspace_files(
            "observable",
            &[("Model/Store.swift", STORE), ("Policy/Write.swift", WRITE)],
        );
        let store = "scip-swift swiftpm App . Store#";
        let value = "scip-swift swiftpm App . Store#value.";
        let hidden = "scip-swift swiftpm App . Store#hidden.";
        let peek = "scip-swift swiftpm App . Store#peek().";
        let write = "scip-swift swiftpm App . write().";
        let index = Index {
            documents: vec![
                Document {
                    path: Cow::Borrowed("Sources/App/Model/Store.swift"),
                    position_encoding: 1,
                    symbols: vec![
                        symbol(store, "App.Store", KIND_CLASS),
                        symbol(value, "App.Store.value : Swift.Int", KIND_PROPERTY),
                        symbol(hidden, "App.Store.hidden : Swift.Int", KIND_PROPERTY),
                        symbol(peek, "App.Store.peek() -> Swift.Int", KIND_METHOD),
                    ],
                    occurrences: vec![
                        occurrence(store, at(STORE, "Store"), true),
                        occurrence(value, at(STORE, "value"), true),
                        occurrence(hidden, at(STORE, "hidden"), true),
                        occurrence(peek, at(STORE, "peek"), true),
                        occurrence(hidden, at_nth(STORE, "hidden", 1), false),
                    ],
                },
                Document {
                    path: Cow::Borrowed("Sources/App/Policy/Write.swift"),
                    position_encoding: 1,
                    symbols: vec![symbol(
                        write,
                        "App.write(_: App.Store) -> ()",
                        KIND_FUNCTION,
                    )],
                    occurrences: vec![
                        occurrence(write, at(WRITE, "write"), true),
                        writing(value, at(WRITE, "value")),
                    ],
                },
            ],
        };
        let model = build(&index, &workspace).unwrap();
        assert!(
            model
                .observable_types
                .iter()
                .any(|item| model.items[item.index()].name == "Store")
        );
        assert_eq!(keys(&model), Vec::<String>::new());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_observable_store_without_private_state_is_not_a_shared_mutable_bag() {
        const STORE: &str = "@Observable final class Store {\n    var items: [Int] = []\n}\n";
        const FIRST: &str = "func empty(_ store: Store) {\n    store.items = []\n}\n";
        const SECOND: &str = "func grow(_ store: Store) {\n    store.items.append(1)\n}\n";
        let (workspace, root) = workspace_files(
            "observable-bag",
            &[
                ("Model/Store.swift", STORE),
                ("Policy/Empty.swift", FIRST),
                ("Use/Grow.swift", SECOND),
            ],
        );
        let store = "scip-swift swiftpm App . Store#";
        let items = "scip-swift swiftpm App . Store#items.";
        let empty = "scip-swift swiftpm App . empty().";
        let grow = "scip-swift swiftpm App . grow().";
        let index = Index {
            documents: vec![
                Document {
                    path: Cow::Borrowed("Sources/App/Model/Store.swift"),
                    position_encoding: 1,
                    symbols: vec![
                        symbol(store, "App.Store", KIND_CLASS),
                        symbol(items, "App.Store.items : [Swift.Int]", KIND_PROPERTY),
                    ],
                    occurrences: vec![
                        occurrence(store, at(STORE, "Store"), true),
                        occurrence(items, at(STORE, "items"), true),
                    ],
                },
                Document {
                    path: Cow::Borrowed("Sources/App/Policy/Empty.swift"),
                    position_encoding: 1,
                    symbols: vec![symbol(
                        empty,
                        "App.empty(_: App.Store) -> ()",
                        KIND_FUNCTION,
                    )],
                    occurrences: vec![
                        occurrence(empty, at(FIRST, "empty"), true),
                        writing(items, at(FIRST, "items")),
                    ],
                },
                Document {
                    path: Cow::Borrowed("Sources/App/Use/Grow.swift"),
                    position_encoding: 1,
                    symbols: vec![symbol(grow, "App.grow(_: App.Store) -> ()", KIND_FUNCTION)],
                    occurrences: vec![
                        occurrence(grow, at(SECOND, "grow"), true),
                        writing(items, at(SECOND, "items")),
                    ],
                },
            ],
        };
        let model = build(&index, &workspace).unwrap();
        assert_eq!(keys(&model), Vec::<String>::new());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_macro_generated_backing_field_needs_a_source_spelling_to_be_a_field() {
        let (workspace, root) = workspace("generated");
        let text = "@Observable final class Model { var value = 0 }\n";
        std::fs::write(root.join("Sources/App/Model/Queue.swift"), text).unwrap();
        let model = "scip-swift swiftpm App . Model#";
        let value = "scip-swift swiftpm App . Model#value.";
        let generated = "scip-swift swiftpm App . Model#_value.";
        let index = Index {
            documents: vec![Document {
                path: Cow::Borrowed("Sources/App/Model/Queue.swift"),
                position_encoding: 1,
                symbols: vec![
                    symbol(model, "App.Model", KIND_CLASS),
                    symbol(value, "App.Model.value : Swift.Int", KIND_PROPERTY),
                    symbol(generated, "App.Model._value : Swift.Int", KIND_PROPERTY),
                ],
                occurrences: vec![
                    occurrence(model, at(text, "Model"), true),
                    occurrence(value, at(text, "value"), true),
                    occurrence(generated, at(text, "Model"), true),
                ],
            }],
        };
        let model = build(&index, &workspace).unwrap();
        assert!(model.items.iter().any(|item| item.name == "Model::value"));
        assert!(!model.items.iter().any(|item| item.name == "Model::_value"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_macro_generated_property_use_needs_a_source_spelling() {
        let (workspace, root) = workspace("generated-use");
        let text = "@Observable final class Model { var value = 0 }\n";
        std::fs::write(root.join("Sources/App/Model/Queue.swift"), text).unwrap();
        let model = "scip-swift swiftpm App . Model#";
        let value = "scip-swift swiftpm App . Model#value.";
        let index = Index {
            documents: vec![Document {
                path: Cow::Borrowed("Sources/App/Model/Queue.swift"),
                position_encoding: 1,
                symbols: vec![
                    symbol(model, "App.Model", KIND_CLASS),
                    symbol(value, "App.Model.value : Swift.Int", KIND_PROPERTY),
                ],
                occurrences: vec![
                    occurrence(model, at(text, "Model"), true),
                    occurrence(value, at(text, "value"), true),
                    occurrence(value, at(text, "Model"), false),
                ],
            }],
        };
        let model = build(&index, &workspace).unwrap();
        assert!(model.references.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn two_free_functions_every_caller_calls_in_one_order_are_the_types_to_keep() {
        const ORDERED: &str = "func admit(_ queue: Queue) {\n    queue.count()\n}\n\nfunc next(_ queue: Queue) -> Int? {\n    queue.pop()\n}\n";
        const RUNNERS: &str = "func run1() -> Int? {\n    let queue = Queue()\n    admit(queue)\n    next(queue)\n}\n\nfunc run2() -> Int? {\n    let queue = Queue()\n    admit(queue)\n    next(queue)\n}\n\nfunc run3() -> Int? {\n    let queue = Queue()\n    admit(queue)\n    next(queue)\n}\n";
        let root = std::env::temp_dir().join(format!("deslop-swift-{}-order", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for directory in ["Model", "Policy", "Use"] {
            std::fs::create_dir_all(root.join("Sources/App").join(directory)).unwrap();
        }
        std::fs::write(root.join("Sources/App/Model/Queue.swift"), QUEUE).unwrap();
        std::fs::write(root.join("Sources/App/Policy/Ordered.swift"), ORDERED).unwrap();
        std::fs::write(root.join("Sources/App/Use/Runners.swift"), RUNNERS).unwrap();
        let workspace = Workspace {
            root: root.clone(),
            targets: vec![Target {
                name: "App".to_owned(),
                directory: "Sources/App".to_owned(),
                sources: vec![
                    "Model/Queue.swift".to_owned(),
                    "Policy/Ordered.swift".to_owned(),
                    "Use/Runners.swift".to_owned(),
                ],
                test: false,
            }],
        };
        let queue = "scip-swift swiftpm App . Queue#";
        let admit = "scip-swift swiftpm App . admit().";
        let next = "scip-swift swiftpm App . next().";
        let run1 = "scip-swift swiftpm App . run1().";
        let run2 = "scip-swift swiftpm App . run2().";
        let run3 = "scip-swift swiftpm App . run3().";
        let mut caller_occurrences = Vec::new();
        for (at_caller, name, symbol) in [(0, "run1", run1), (1, "run2", run2), (2, "run3", run3)] {
            caller_occurrences.push(occurrence(symbol, at(RUNNERS, name), true));
            caller_occurrences.push(occurrence(
                admit,
                at_nth(RUNNERS, "admit(", at_caller),
                false,
            ));
            caller_occurrences.push(occurrence(next, at_nth(RUNNERS, "next(", at_caller), false));
        }
        let index = Index {
            documents: vec![
                Document {
                    path: Cow::Borrowed("Sources/App/Model/Queue.swift"),
                    position_encoding: 1,
                    symbols: vec![symbol(queue, "App.Queue", KIND_STRUCT)],
                    occurrences: vec![occurrence(queue, at(QUEUE, "Queue"), true)],
                },
                Document {
                    path: Cow::Borrowed("Sources/App/Policy/Ordered.swift"),
                    position_encoding: 1,
                    symbols: vec![
                        symbol(admit, "App.admit(_: App.Queue) -> ()", KIND_FUNCTION),
                        symbol(next, "App.next(_: App.Queue) -> Swift.Int?", KIND_FUNCTION),
                    ],
                    occurrences: vec![
                        occurrence(admit, at(ORDERED, "admit"), true),
                        occurrence(next, at(ORDERED, "next"), true),
                    ],
                },
                Document {
                    path: Cow::Borrowed("Sources/App/Use/Runners.swift"),
                    position_encoding: 1,
                    symbols: vec![
                        symbol(run1, "App.run1() -> Swift.Int?", KIND_FUNCTION),
                        symbol(run2, "App.run2() -> Swift.Int?", KIND_FUNCTION),
                        symbol(run3, "App.run3() -> Swift.Int?", KIND_FUNCTION),
                    ],
                    occurrences: caller_occurrences,
                },
            ],
        };
        let model = build(&index, &workspace).unwrap();
        let keys = keys(&model);
        assert!(
            keys.contains(&"call-order App::Policy::admit,next".to_owned()),
            "{keys:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn references_between_swift_directories_form_the_module_cycle() {
        let left = "class Left { var right: Right? }\n";
        let right = "class Right { var left: Left? }\n";
        let root = std::env::temp_dir().join(format!("deslop-swift-{}-cycle", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Sources/App/Left")).unwrap();
        std::fs::create_dir_all(root.join("Sources/App/Right")).unwrap();
        std::fs::write(root.join("Sources/App/Left/Left.swift"), left).unwrap();
        std::fs::write(root.join("Sources/App/Right/Right.swift"), right).unwrap();
        let workspace = Workspace {
            root: root.clone(),
            targets: vec![Target {
                name: "App".to_owned(),
                directory: "Sources/App".to_owned(),
                sources: vec!["Left/Left.swift".to_owned(), "Right/Right.swift".to_owned()],
                test: false,
            }],
        };
        let left_type = "scip-swift swiftpm App . Left#";
        let right_type = "scip-swift swiftpm App . Right#";
        let index = Index {
            documents: vec![
                Document {
                    path: Cow::Borrowed("Sources/App/Left/Left.swift"),
                    position_encoding: 1,
                    symbols: vec![symbol(left_type, "App.Left", KIND_CLASS)],
                    occurrences: vec![
                        occurrence(left_type, at(left, "Left"), true),
                        occurrence(right_type, at(left, "Right"), false),
                    ],
                },
                Document {
                    path: Cow::Borrowed("Sources/App/Right/Right.swift"),
                    position_encoding: 1,
                    symbols: vec![symbol(right_type, "App.Right", KIND_CLASS)],
                    occurrences: vec![
                        occurrence(right_type, at(right, "Right"), true),
                        occurrence(left_type, at(right, "Left"), false),
                    ],
                },
            ],
        };
        let model = build(&index, &workspace).unwrap();
        let keys = keys(&model);
        assert!(
            keys.contains(&"module-cycle App::Left,App::Right".to_owned()),
            "{keys:?}"
        );
        assert!(
            keys.contains(&"tangle App::Left::Left,App::Right::Right".to_owned()),
            "{keys:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
