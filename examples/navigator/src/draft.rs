//! Decoding a tool call's JSON input as it streams in, into the text the navigator reads.

use harness_core::AgentId;

/// A watched call's input decoded for reading: a `✎` header naming the file, then the replaced
/// text as `-` lines and the new text as `+` lines.
#[derive(Clone)]
pub(crate) struct Draft {
    pub(crate) tool_use: String,
    pub(crate) name: String,
    pub(crate) driver: AgentId,
    pub(crate) path: String,
    text: String,
    /// The line being typed.
    line: String,
    /// The JSON key of the string being typed.
    field: String,
    pub(crate) done: bool,
}

impl Draft {
    pub(crate) fn new(tool_use: &str, name: &str, driver: AgentId) -> Self {
        Self {
            tool_use: tool_use.into(),
            name: name.into(),
            driver,
            path: String::new(),
            text: String::new(),
            line: String::new(),
            field: String::new(),
            done: false,
        }
    }

    /// Take in one piece, pushing each line it completes onto `lines`. Whether it ended a hunk of
    /// new text.
    pub(crate) fn feed(&mut self, piece: Piece, lines: &mut Vec<String>) -> bool {
        match piece {
            Piece::Start(key) => {
                self.field = key;
                self.line.clear();
            }
            Piece::Char(c) if self.field == "file_path" => self.path.push(c),
            Piece::Char('\n') => self.end_line(lines),
            Piece::Char(c) => self.line.push(c),
            Piece::End if self.field == "file_path" => {
                let header = if self.text.is_empty() {
                    format!("✎ {} {}", self.name, self.path)
                } else {
                    format!("✎ {}", self.path)
                };
                self.push(header, lines);
            }
            Piece::End => {
                if !self.line.is_empty() {
                    self.end_line(lines);
                }
                return self.marker() == Some('+');
            }
        }
        false
    }

    fn end_line(&mut self, lines: &mut Vec<String>) {
        let code = std::mem::take(&mut self.line);
        if let Some(marker) = self.marker() {
            if self.text.is_empty() {
                self.push(format!("✎ {}", self.name), lines);
            }
            self.push(format!("{marker} {code}"), lines);
        }
    }

    fn push(&mut self, line: String, lines: &mut Vec<String>) {
        self.text.push_str(&line);
        self.text.push('\n');
        lines.push(line);
    }

    /// The line being typed, marked, taking it so it is not shown again.
    pub(crate) fn cut_line(&mut self) -> Option<String> {
        let marker = self.marker()?;
        let code = std::mem::take(&mut self.line);
        Some(format!("{marker} {code}"))
    }

    fn marker(&self) -> Option<char> {
        match self.field.as_str() {
            "oldText" => Some('-'),
            "newText" | "content" => Some('+'),
            _ => None,
        }
    }

    pub(crate) fn so_far(&self) -> String {
        match self.marker() {
            Some(marker) if !self.line.is_empty() => format!("{}{marker} {}", self.text, self.line),
            _ => self.text.clone(),
        }
    }
}

/// A piece of a JSON string value: its start, with the key it belongs to, a decoded character,
/// or its end.
#[derive(Debug, PartialEq)]
pub(crate) enum Piece {
    Start(String),
    Char(char),
    End,
}

/// Decodes the string values of JSON text that arrives in arbitrary pieces.
#[derive(Default)]
pub(crate) struct Scan {
    containers: Vec<char>,
    expect_key: bool,
    in_string: bool,
    in_key: bool,
    key: String,
    /// The escape being read, after its backslash.
    escape: Option<String>,
}

impl Scan {
    pub(crate) fn feed(&mut self, json: &str) -> Vec<Piece> {
        let mut pieces = Vec::new();
        for c in json.chars() {
            if let Some(mut escape) = self.escape.take() {
                escape.push(c);
                let decoded = match escape.as_bytes()[0] {
                    b'n' => '\n',
                    b't' => '\t',
                    b'r' => '\r',
                    b'u' if escape.len() < 5 => {
                        self.escape = Some(escape);
                        continue;
                    }
                    b'u' => u32::from_str_radix(&escape[1..], 16)
                        .ok()
                        .and_then(char::from_u32)
                        .unwrap_or('\u{fffd}'),
                    _ => c,
                };
                self.char(decoded, &mut pieces);
            } else if self.in_string {
                match c {
                    '\\' => self.escape = Some(String::new()),
                    '"' => {
                        self.in_string = false;
                        if !self.in_key {
                            pieces.push(Piece::End);
                        }
                    }
                    c => self.char(c, &mut pieces),
                }
            } else {
                match c {
                    '"' => {
                        self.in_string = true;
                        self.in_key = self.expect_key;
                        if self.in_key {
                            self.key.clear();
                        } else {
                            pieces.push(Piece::Start(self.key.clone()));
                        }
                    }
                    '{' | '[' => {
                        self.containers.push(c);
                        self.expect_key = c == '{';
                    }
                    '}' | ']' => {
                        self.containers.pop();
                    }
                    ',' => self.expect_key = self.containers.last() == Some(&'{'),
                    ':' => self.expect_key = false,
                    _ => {}
                }
            }
        }
        pieces
    }

    fn char(&mut self, c: char, pieces: &mut Vec<Piece>) {
        if self.in_key {
            self.key.push(c);
        } else {
            pieces.push(Piece::Char(c));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(chunks: &[&str]) -> (String, Vec<bool>) {
        let mut scan = Scan::default();
        let mut draft = Draft::new("t", "edit", AgentId::new());
        let mut hunks = Vec::new();
        for chunk in chunks {
            for piece in scan.feed(chunk) {
                hunks.push(draft.feed(piece, &mut Vec::new()));
            }
        }
        (draft.so_far(), hunks)
    }

    #[test]
    fn a_draft_decodes_however_the_json_is_split() {
        let json = r#"{"file_path": "a.py", "edits": [{"oldText": "x = 1\n", "newText": "x = \"\u00e9\"\n\ty = 2"}]}"#;
        let whole = decode(&[json]).0;
        assert_eq!(whole, "✎ edit a.py\n- x = 1\n+ x = \"é\"\n+ \ty = 2\n");
        let late = r#"{"edits": [{"newText": "y"}], "file_path": "a.py"}"#;
        assert_eq!(decode(&[late]).0, "✎ edit\n+ y\n✎ a.py\n");
        let bytes: Vec<String> = json.chars().map(String::from).collect();
        let split: Vec<&str> = bytes.iter().map(String::as_str).collect();
        assert_eq!(decode(&split).0, whole);
    }

    #[test]
    fn an_unfinished_draft_ends_with_the_line_being_typed() {
        let (text, hunks) = decode(&[r#"{"file_path": "a.py", "edits": [{"newText": "ab\ncd"#]);
        assert_eq!(text, "✎ edit a.py\n+ ab\n+ cd");
        assert!(!hunks.contains(&true));
        let (_, hunks) = decode(&[r#"{"edits": [{"newText": "ab"}, {"oldText": "c"#]);
        assert_eq!(hunks.iter().filter(|h| **h).count(), 1);
    }
}
