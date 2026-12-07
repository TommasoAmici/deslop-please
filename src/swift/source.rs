//! The little Swift source reading the model needs: which body holds a name, and whether a property access only reads
//! its value. Symbol resolution belongs to the index; this only reads the text around the ranges it gives.

use crate::scip::{Position, Range};

pub struct Source {
    text: String,
    /// Comments and string bodies replaced by spaces, with newlines and byte offsets kept.
    code: Vec<u8>,
    line_starts: Vec<usize>,
    encoding: Encoding,
}

#[derive(Clone, Copy)]
pub enum Encoding {
    Utf8,
    Utf16,
    Utf32,
}

impl Encoding {
    pub fn from_scip(value: u64) -> Encoding {
        match value {
            2 => Encoding::Utf16,
            3 => Encoding::Utf32,
            _ => Encoding::Utf8,
        }
    }
}

pub struct Body {
    pub range: std::ops::Range<usize>,
}

impl Source {
    pub fn with_encoding(text: String, encoding: Encoding) -> Source {
        let code = mask_comments_and_strings(&text);
        let line_starts = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(at, _)| at + 1))
            .collect();
        Source {
            text,
            code,
            line_starts,
            encoding,
        }
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn offset(&self, position: Position) -> Option<usize> {
        let line = *self.line_starts.get(position.line as usize)?;
        let end = self
            .line_starts
            .get(position.line as usize + 1)
            .copied()
            .unwrap_or(self.text.len());
        let text = self.text.get(line..end)?;
        let column = match self.encoding {
            Encoding::Utf8 => position.column as usize,
            Encoding::Utf16 => {
                let mut units = 0usize;
                let mut at = 0usize;
                for character in text.chars() {
                    if units >= position.column as usize {
                        break;
                    }
                    units += character.len_utf16();
                    at += character.len_utf8();
                }
                if units != position.column as usize {
                    return None;
                }
                at
            }
            Encoding::Utf32 => {
                let mut count = 0usize;
                let mut at = 0usize;
                for character in text.chars() {
                    if count >= position.column as usize {
                        break;
                    }
                    count += 1;
                    at += character.len_utf8();
                }
                if count != position.column as usize {
                    return None;
                }
                at
            }
        };
        let at = line.checked_add(column)?;
        (at <= end).then_some(at)
    }

    pub fn range(&self, range: Range) -> Option<std::ops::Range<usize>> {
        Some(self.offset(range.start)?..self.offset(range.end)?)
    }

    /// The body after a declaration's name, before the next declaration at
    /// `limit`. A body is braces, or a single expression after `=`.
    pub fn body_after(&self, declaration: Range, limit: usize) -> Option<Body> {
        let mut at = self.offset(declaration.end)?.min(limit);
        let mut round = 0usize;
        let mut square = 0usize;
        while at < limit {
            match self.code[at] {
                b'(' => round += 1,
                b')' => round = round.saturating_sub(1),
                b'[' => square += 1,
                b']' => square = square.saturating_sub(1),
                b'{' if round == 0 && square == 0 => {
                    return matching_brace(&self.code, at).map(|end| Body { range: at..end });
                }
                b'=' if round == 0 && square == 0 => {
                    if self.code.get(at + 1) == Some(&b'=') {
                        at += 2;
                        continue;
                    }
                    let expression = self.next_code(at + 1, limit)?;
                    if self.code[expression] == b'{' {
                        return matching_brace(&self.code, expression).map(|end| Body {
                            range: expression..end,
                        });
                    }
                    return Some(Body {
                        range: expression..self.line_end(limit),
                    });
                }
                b';' if round == 0 && square == 0 => return None,
                _ => {}
            }
            at += 1;
        }
        None
    }

    /// The smallest of `bodies` that holds `at`.
    pub fn holder<'a>(&'a self, bodies: &'a [(Body, usize)], at: usize) -> Option<usize> {
        bodies
            .iter()
            .filter(|(body, _)| body.range.start <= at && at < body.range.end)
            .min_by_key(|(body, _)| body.range.len())
            .map(|(_, item)| *item)
    }

    /// Whether a definition range spells the declaration's source name.
    /// Compiler-generated members can point at the macro or owning type instead.
    pub fn spells(&self, range: Range, name: &str) -> bool {
        let Some(bytes) = self.range(range) else {
            return false;
        };
        let Some(written) = self.text.get(bytes) else {
            return false;
        };
        written.trim_matches('`') == name
    }

    /// Whether a use range spells the member's source name, including `queue.items`.
    pub fn spells_use(&self, range: Range, name: &str) -> bool {
        self.spells(range, name)
            || self.range(range).is_some_and(|bytes| {
                self.text
                    .get(bytes)
                    .is_some_and(|written| written.trim_matches('`').ends_with(&format!(".{name}")))
            })
    }

    /// A getter's value, or a stored property's, is only read when the code
    /// does not call a method on it: `queue.count` reads a number,
    /// `queue.items[0]` reads an element, `export?.items` reads through an
    /// optional, and `failure.message != nil` compares the value it read.
    /// `queue.items.append` works on the collection and
    /// `queue.items.removeAll()` changes it, which the index marks as a write
    /// of `items` as well.
    pub fn only_reads(&self, range: Range) -> bool {
        let Some(mut at) = self.offset(range.end) else {
            return false;
        };
        loop {
            let Some(next) = self.next_code(at, self.code.len()) else {
                return true;
            };
            match self.code[next] {
                b'?' | b'!' if self.code.get(next + 1) != Some(&b'=') => at = next + 1,
                b'.' => {
                    let mut name_end = next + 1;
                    while self
                        .code
                        .get(name_end)
                        .is_some_and(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
                    {
                        name_end += 1;
                    }
                    match self.next_code(name_end, self.code.len()) {
                        Some(after) if self.code[after] == b'(' => return false,
                        _ => at = name_end,
                    }
                }
                b'[' => {
                    let Some(close) = matching_square(&self.code, next) else {
                        return false;
                    };
                    if let Some(after) = self.next_code(close + 1, self.code.len()) {
                        let byte = self.code[after];
                        let following = self.code.get(after + 1).copied();
                        if byte == b'=' && following != Some(b'=') {
                            return false;
                        }
                        if matches!(
                            byte,
                            b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^' | b'<' | b'>'
                        ) && following == Some(b'=')
                        {
                            return false;
                        }
                    }
                    at = close + 1;
                }
                b'(' => return false,
                _ => return true,
            }
        }
    }

    /// Whether the declaration whose name starts at `range` says `let`, so no
    /// code can assign it. Available Swift writes `let`/`var` before the name
    /// on the same line.
    pub fn declares_let(&self, range: Range) -> bool {
        let Some(start) = self.offset(range.start) else {
            return false;
        };
        let line_start = self.text[..start].rfind('\n').map_or(0, |at| at + 1);
        let head = String::from_utf8_lossy(&self.code[line_start..start]);
        head.split(|c: char| !c.is_alphanumeric() && c != '_')
            .rfind(|word| *word == "let" || *word == "var")
            == Some("let")
    }

    /// Whether the declaration whose name starts at `range` restricts writes
    /// to its own file or module with `private(set)`, `fileprivate(set)` or
    /// `internal(set)`, so code outside reads a value it cannot change.
    pub fn declares_private_set(&self, range: Range) -> bool {
        let Some(start) = self.offset(range.start) else {
            return false;
        };
        let line_start = self.text[..start].rfind('\n').map_or(0, |at| at + 1);
        let head = String::from_utf8_lossy(&self.code[line_start..start]);
        let compact: String = head.chars().filter(|c| !c.is_whitespace()).collect();
        ["private(set)", "fileprivate(set)", "internal(set)"]
            .iter()
            .any(|modifier| compact.contains(modifier))
    }

    /// Whether the type declared at `range` names `Codable`, `Decodable` or
    /// `Encodable` among its conformances before its body opens.
    pub fn conforms_to_codable(&self, range: Range) -> bool {
        let Some(start) = self.offset(range.end) else {
            return false;
        };
        let limit = (start + 500).min(self.code.len());
        let header = self.code[start..limit]
            .split(|&byte| byte == b'{' || byte == b'}')
            .next()
            .unwrap_or(&[]);
        let header = String::from_utf8_lossy(header);
        header
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .any(|word| matches!(word, "Codable" | "Decodable" | "Encodable"))
    }

    /// Whether the type declared at `range` carries the `@Observable` macro,
    /// on its own line or on an attribute line just above it.
    pub fn is_observable(&self, range: Range) -> bool {
        let Some(start) = self.offset(range.start) else {
            return false;
        };
        let mut begin = self.text[..start].rfind('\n').map_or(0, |at| at + 1);
        while begin > 0 {
            let previous_start = self.text[..begin - 1].rfind('\n').map_or(0, |at| at + 1);
            if !self.text[previous_start..begin].trim().starts_with('@') {
                break;
            }
            begin = previous_start;
        }
        self.text[begin..start].contains("@Observable")
    }

    fn next_code(&self, mut at: usize, limit: usize) -> Option<usize> {
        while at < limit {
            if !self.code[at].is_ascii_whitespace() {
                return Some(at);
            }
            at += 1;
        }
        None
    }

    fn line_end(&self, limit: usize) -> usize {
        self.code[limit..]
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(limit, |at| limit + at)
    }
}

fn matching_brace(code: &[u8], open: usize) -> Option<usize> {
    matching(code, open, b'{', b'}')
}

fn matching_square(code: &[u8], open: usize) -> Option<usize> {
    matching(code, open, b'[', b']')
}

fn matching(code: &[u8], open: usize, opening: u8, closing: u8) -> Option<usize> {
    let mut depth = 0usize;
    for (at, &byte) in code.iter().enumerate().skip(open) {
        if byte == opening {
            depth += 1;
        } else if byte == closing {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(at);
            }
        }
    }
    None
}

/// Keep every byte's place, but hide comments and string contents from the
/// brace and delimiter scan. Nested block comments are legal Swift.
fn mask_comments_and_strings(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut code = bytes.to_vec();
    let mut at = 0usize;
    while at < bytes.len() {
        if bytes[at..].starts_with(b"//") {
            while at < bytes.len() && bytes[at] != b'\n' {
                hide(&mut code, at);
                at += 1;
            }
        } else if bytes[at..].starts_with(b"/*") {
            let mut depth = 1usize;
            hide(&mut code, at);
            hide(&mut code, at + 1);
            at += 2;
            while at < bytes.len() && depth > 0 {
                if bytes[at..].starts_with(b"/*") {
                    depth += 1;
                    hide(&mut code, at);
                    hide(&mut code, at + 1);
                    at += 2;
                } else if bytes[at..].starts_with(b"*/") {
                    depth -= 1;
                    hide(&mut code, at);
                    hide(&mut code, at + 1);
                    at += 2;
                } else {
                    hide(&mut code, at);
                    at += 1;
                }
            }
        } else if bytes[at] == b'"' {
            let triple = bytes[at..].starts_with(b"\"\"\"");
            let quote_len = if triple { 3 } else { 1 };
            for offset in 0..quote_len {
                hide(&mut code, at + offset);
            }
            at += quote_len;
            while at < bytes.len() {
                if bytes[at..].starts_with(if triple { b"\"\"\"" } else { b"\"" }) {
                    for offset in 0..quote_len {
                        hide(&mut code, at + offset);
                    }
                    at += quote_len;
                    break;
                }
                if bytes[at] == b'\\' && at + 1 < bytes.len() {
                    hide(&mut code, at);
                    hide(&mut code, at + 1);
                    at += 2;
                } else {
                    hide(&mut code, at);
                    at += 1;
                }
            }
        } else {
            at += 1;
        }
    }
    code
}

fn hide(code: &mut [u8], at: usize) {
    if code[at] != b'\n' {
        code[at] = b' ';
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(text: &str) -> Source {
        Source::with_encoding(text.to_owned(), Encoding::Utf8)
    }

    fn range(text: &str, needle: &str) -> Range {
        let at = text.find(needle).unwrap();
        let line = text[..at].bytes().filter(|&byte| byte == b'\n').count() as u32;
        let column = (at - text[..at].rfind('\n').map_or(0, |at| at + 1)) as u32;
        Range {
            start: Position { line, column },
            end: Position {
                line,
                column: column + needle.len() as u32,
            },
        }
    }

    #[test]
    fn finds_a_method_body_past_a_multiline_signature_and_ignores_braces_in_strings() {
        let text = "struct Q {\n  func save(\n    _ value: Int\n  ) -> Bool {\n    let x = \"}\"\n    return true\n  }\n}\n";
        let source = source(text);
        let body = source
            .body_after(
                range(text, "save"),
                text.find("struct Q").unwrap() + text.len(),
            )
            .unwrap();
        let held = &source.text[body.range.clone()];
        assert!(held.starts_with('{'));
        assert!(held.trim_end().ends_with("return true"));
    }

    #[test]
    fn comments_and_nested_block_comments_do_not_open_bodies() {
        let text = "/* { /* } */ } */\nfunc f() { /* } */ }\n";
        let source = source(text);
        let body = source.body_after(range(text, "f"), text.len()).unwrap();
        assert_eq!(&source.text[body.range], "{ /* } */ ");
    }

    #[test]
    fn positions_use_the_encoding_the_index_declares() {
        let text = "let 🚀 = queue.items\n";
        let utf16 = Source::with_encoding(text.to_owned(), Encoding::Utf16);
        let utf32 = Source::with_encoding(text.to_owned(), Encoding::Utf32);
        assert_eq!(
            utf16.offset(Position {
                line: 0,
                column: 15
            }),
            Some(text.find("items").unwrap())
        );
        assert_eq!(
            utf32.offset(Position {
                line: 0,
                column: 14
            }),
            Some(text.find("items").unwrap())
        );
    }

    #[test]
    fn a_definition_spells_only_the_name_written_at_its_range() {
        let text = "@Observable final class Model { var value = 0 }\n";
        let source = Source::with_encoding(text.to_owned(), Encoding::Utf8);
        assert!(source.spells(range(text, "value"), "value"));
        assert!(!source.spells(range(text, "Model"), "_value"));
        assert!(!source.spells(range(text, "@Observable"), "_value"));
    }

    #[test]
    fn a_property_read_is_a_copy_until_the_code_reaches_through_it() {
        for (text, read) in [
            ("let n = queue.count\n", true),
            ("queue.items.append(1)\n", false),
            ("let n = queue.items[0]\n", true),
            ("queue.items[0] = 1\n", false),
            ("queue.items[0] += 1\n", false),
            ("_ = queue.count()\n", false),
            ("let n = export?.items.count\n", true),
            ("if queue.items.isEmpty { }\n", true),
            ("let n = queue.items.isEmpty && queue.limit > 0\n", true),
        ] {
            let source = source(text);
            let name = if text.contains("items") {
                "items"
            } else if text.contains("export") {
                "export"
            } else {
                "count"
            };
            assert_eq!(source.only_reads(range(text, name)), read, "{text}");
        }
    }

    #[test]
    fn a_setter_restricted_to_its_file_or_module_is_read_only_outside_it() {
        for (text, guarded) in [
            ("public private(set) var items: [Int] = []\n", true),
            ("    fileprivate(set) var items = 0\n", true),
            ("public internal(set) var items = 0\n", true),
            ("public private var items = 0\n", false),
            ("var items = 0\n", false),
        ] {
            let source = source(text);
            assert_eq!(
                source.declares_private_set(range(text, "items")),
                guarded,
                "{text}"
            );
        }
    }

    #[test]
    fn an_observable_class_is_recognized_by_its_attribute() {
        for (text, needle, observable) in [
            ("@Observable final class Store {\n", "Store", true),
            (
                "@MainActor @Observable\npublic final class Store {\n",
                "Store",
                true,
            ),
            (
                "@MainActor\n@Observable\nfinal class Store {\n",
                "Store",
                true,
            ),
            ("final class Store {\n", "Store", false),
            ("@Observable struct Value {\n", "Value", true),
        ] {
            let source = source(text);
            assert_eq!(
                source.is_observable(range(text, needle)),
                observable,
                "{text}"
            );
        }
    }

    #[test]
    fn a_type_conforms_to_codable_when_its_header_names_one_of_its_protocols() {
        for (text, needle, codable) in [
            ("struct Config: Codable {\n", "Config", true),
            ("struct Config: Equatable, Decodable {\n", "Config", true),
            ("final class Row: Observable, Encodable {\n", "Row", true),
            ("struct Config: Equatable {\n", "Config", false),
            ("struct Config {\n", "Config", false),
        ] {
            let source = source(text);
            assert_eq!(
                source.conforms_to_codable(range(text, needle)),
                codable,
                "{text}"
            );
        }
    }
}
