//! `TOOL_PREFIX`: a prefix in front of every tool name.
//!
//! Names such as `save_memory`, `get_profile` or `get_library` are common,
//! and a client that connects several servers shows their tools in one
//! list. An operator can therefore put a prefix in front of every tool of
//! this server (`--tool-prefix steam_`, or `TOOL_PREFIX`), and the server
//! is then consistent about it everywhere a tool is named:
//!
//! - `tools/list` and `tools/call` use the prefixed names, and a name
//!   without the prefix is unknown;
//! - every text the server writes for a model names the tools as the client
//!   lists them: tool descriptions and schemas, the server instructions,
//!   prompts, skills, the text of tool results and error messages;
//! - the MCP Apps views call the prefixed names (see [`crate::ui`]).
//!
//! The rest of the crate knows nothing about it. Tools are registered,
//! dispatched and described under their own names, and
//! [`crate::server`] translates at the edge with [`ToolNames`]: names on
//! the way in, text on the way out. Without a prefix nothing is translated
//! and every byte the server sends is what it would send otherwise.
//!
//! Text is translated word by word: a run of letters, digits and `_` that
//! is exactly a tool name gets the prefix. That also applies to a tool name
//! inside text the server only passes on (a memory that says
//! `save_memory`), which then reads like the rest of the result; the
//! `structuredContent` of a result is data and is never touched.

use std::borrow::Cow;
use std::collections::HashSet;
use std::str::FromStr;

use rmcp::model::{
    CallToolResponse, CallToolResult, ContentBlock, JsonObject, ReadResourceResult,
    ResourceContents, Tool,
};
use serde_json::Value;

/// Longest prefix that is accepted, in characters. The longest tool name
/// has 19, and names of up to 64 are valid everywhere.
pub const MAX_TOOL_PREFIX_CHARS: usize = 32;

/// A validated tool name prefix; empty for none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolPrefix(String);

/// Why a prefix was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidToolPrefix {
    #[error("it has {chars} characters and at most {MAX_TOOL_PREFIX_CHARS} are allowed")]
    TooLong { chars: usize },
    #[error("only ASCII letters, digits, `_` and `-` are allowed")]
    Character,
}

impl FromStr for ToolPrefix {
    type Err = InvalidToolPrefix;

    /// Surrounding whitespace is dropped; an empty value is no prefix.
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let prefix = raw.trim();
        // Checked first: a long value is then never counted by bytes.
        if !prefix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(InvalidToolPrefix::Character);
        }
        if prefix.len() > MAX_TOOL_PREFIX_CHARS {
            return Err(InvalidToolPrefix::TooLong {
                chars: prefix.len(),
            });
        }
        Ok(ToolPrefix(prefix.to_owned()))
    }
}

impl ToolPrefix {
    /// No prefix: tools keep their own names.
    pub fn none() -> Self {
        ToolPrefix::default()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Display for ToolPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// The tools of this server under a prefix: translates names coming in and
/// text going out.
#[derive(Debug, Clone, Default)]
pub(crate) struct ToolNames {
    prefix: ToolPrefix,
    /// The names the tools are registered under, without the prefix.
    names: HashSet<String>,
}

impl ToolNames {
    /// `names` are the tools as registered. Each must be a single word
    /// (letters, digits, `_`), which is what makes translating text safe.
    pub(crate) fn new(prefix: ToolPrefix, names: impl IntoIterator<Item = String>) -> Self {
        let names: HashSet<String> = names.into_iter().collect();
        debug_assert!(
            names
                .iter()
                .all(|name| !name.is_empty() && name.bytes().all(is_word)),
            "tool names are single words: {names:?}"
        );
        ToolNames { prefix, names }
    }

    /// Whether names and text pass through unchanged.
    pub(crate) fn is_plain(&self) -> bool {
        self.prefix.is_empty()
    }

    pub(crate) fn prefix(&self) -> &ToolPrefix {
        &self.prefix
    }

    /// The name a tool is registered under, for the name a client sent.
    /// `None` when that is not one of this server's tools as it lists
    /// them: with a prefix, the bare name of a tool is unknown too.
    pub(crate) fn registered<'a>(&self, listed: &'a str) -> Option<&'a str> {
        listed
            .strip_prefix(self.prefix.as_str())
            .filter(|name| self.names.contains(*name))
    }

    /// `text` with every tool named as the client lists it.
    pub(crate) fn in_text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if self.is_plain() {
            return Cow::Borrowed(text);
        }
        let bytes = text.as_bytes();
        let mut translated: Option<String> = None;
        // Everything before this offset is in `translated` already.
        let mut copied = 0;
        let mut at = 0;
        while at < bytes.len() {
            if !is_word(bytes[at]) {
                at += 1;
                continue;
            }
            // Words are ASCII, so both ends are character boundaries.
            let end = at + bytes[at..].iter().take_while(|b| is_word(**b)).count();
            let word = &text[at..end];
            if self.names.contains(word) {
                let out = translated.get_or_insert_with(|| String::with_capacity(text.len() + 64));
                out.push_str(&text[copied..at]);
                out.push_str(self.prefix.as_str());
                out.push_str(word);
                copied = end;
            }
            at = end;
        }
        match translated {
            Some(mut out) => {
                out.push_str(&text[copied..]);
                Cow::Owned(out)
            }
            None => Cow::Borrowed(text),
        }
    }

    /// Translates `text` in place.
    pub(crate) fn translate(&self, text: &mut String) {
        if let Cow::Owned(translated) = self.in_text(text) {
            *text = translated;
        }
    }

    /// Translates an optional text, such as a description, in place.
    pub(crate) fn translate_optional<T>(&self, text: &mut Option<T>)
    where
        T: AsRef<str> + From<String>,
    {
        if let Some(current) = text
            && let Cow::Owned(translated) = self.in_text(current.as_ref())
        {
            *text = Some(translated.into());
        }
    }

    /// A tool as `tools/list` presents it: its name with the prefix, and
    /// its description and the descriptions in its schemas naming the
    /// other tools the same way.
    pub(crate) fn listed(&self, mut tool: Tool) -> Tool {
        if self.is_plain() {
            return tool;
        }
        tool.name = format!("{}{}", self.prefix, tool.name).into();
        self.translate_optional(&mut tool.description);
        let mut input = (*tool.input_schema).clone();
        self.translate_descriptions(&mut input);
        tool.input_schema = input.into();
        if let Some(output) = &tool.output_schema {
            let mut output = (**output).clone();
            self.translate_descriptions(&mut output);
            tool.output_schema = Some(output.into());
        }
        tool
    }

    /// Translates every `description` in a JSON Schema. Nothing else in a
    /// schema is prose: property names, enum values and defaults are part
    /// of the contract and stay as they are.
    fn translate_descriptions(&self, schema: &mut JsonObject) {
        for (key, value) in schema.iter_mut() {
            match value {
                Value::String(text) if key == "description" => self.translate(text),
                other => self.translate_nested(other),
            }
        }
    }

    fn translate_nested(&self, value: &mut Value) {
        match value {
            Value::Object(object) => self.translate_descriptions(object),
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| self.translate_nested(item)),
            _ => {}
        }
    }

    /// Translates the text a tool result carries for the model. Its
    /// `structuredContent` is left alone.
    pub(crate) fn translate_result(&self, result: &mut CallToolResult) {
        if self.is_plain() {
            return;
        }
        for block in &mut result.content {
            if let ContentBlock::Text(text) = block {
                self.translate(&mut text.text);
            }
        }
    }

    /// Translates whatever a tool call answered with.
    pub(crate) fn translate_response(&self, response: &mut CallToolResponse) {
        if let CallToolResponse::Complete(result) = response {
            self.translate_result(result);
        }
    }

    /// Translates a resource the server wrote as prose (Markdown). JSON
    /// resources are data, like `structuredContent`.
    pub(crate) fn translate_resource(&self, read: &mut ReadResourceResult) {
        if self.is_plain() {
            return;
        }
        for contents in &mut read.contents {
            if let ResourceContents::TextResourceContents {
                mime_type: Some(mime_type),
                text,
                ..
            } = contents
                && mime_type == "text/markdown"
            {
                self.translate(text);
            }
        }
    }

    /// Translates the text blocks of a tool result in its JSON form, which
    /// is how a finished task holds it.
    pub(crate) fn translate_result_json(&self, result: &mut JsonObject) {
        if self.is_plain() {
            return;
        }
        let Some(Value::Array(blocks)) = result.get_mut("content") else {
            return;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("text") {
                continue;
            }
            if let Some(Value::String(text)) = block.get_mut("text") {
                self.translate(text);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use rmcp::object;

    use super::*;

    fn names(prefix: &str) -> ToolNames {
        ToolNames::new(
            prefix.parse().expect("prefix"),
            ["get_game", "save_memory", "delete_all_memories"].map(str::to_owned),
        )
    }

    #[test]
    fn a_prefix_is_short_and_made_of_name_characters() {
        for good in ["", "steam_", "Steam-", "s2", "  steam_  ", &"a".repeat(32)] {
            let prefix: ToolPrefix = good.parse().expect(good);
            assert_eq!(prefix.as_str(), good.trim());
        }
        assert!("   ".parse::<ToolPrefix>().expect("blank").is_empty());
        assert_eq!(ToolPrefix::none(), "".parse().expect("empty"));
        assert_eq!(
            "a".repeat(33).parse::<ToolPrefix>(),
            Err(InvalidToolPrefix::TooLong { chars: 33 })
        );
        for bad in [
            "steam.",
            "steam ",
            "my steam_",
            "steam/",
            "dämpf_",
            "a\"b",
            "x\ny",
        ] {
            // A trailing space is trimmed, so it is not an error by itself.
            if bad.trim() != bad && bad.trim().parse::<ToolPrefix>().is_ok() {
                continue;
            }
            assert_eq!(
                bad.parse::<ToolPrefix>(),
                Err(InvalidToolPrefix::Character),
                "{bad:?}"
            );
        }
        // Every tool name stays a valid one: at most 64 name characters.
        assert!(MAX_TOOL_PREFIX_CHARS + "delete_all_memories".len() <= 64);
    }

    #[test]
    fn names_are_translated_on_the_way_in() {
        let prefixed = names("steam_");
        assert_eq!(prefixed.registered("steam_get_game"), Some("get_game"));
        assert_eq!(prefixed.registered("get_game"), None, "the bare name");
        assert_eq!(prefixed.registered("steam_get_games"), None);
        assert_eq!(prefixed.registered("steam_"), None);
        assert_eq!(prefixed.registered("other_get_game"), None);

        let plain = names("");
        assert!(plain.is_plain());
        assert_eq!(plain.registered("get_game"), Some("get_game"));
        assert_eq!(plain.registered("steam_get_game"), None);
    }

    #[test]
    fn text_names_tools_as_the_client_lists_them() {
        let prefixed = names("steam_");
        for (text, expected) in [
            (
                "Call get_game, then save_memory.",
                "Call steam_get_game, then steam_save_memory.",
            ),
            ("`get_game`", "`steam_get_game`"),
            ("get_game", "steam_get_game"),
            (
                "(save_memory)\nget_game",
                "(steam_save_memory)\nsteam_get_game",
            ),
            (
                "delete_all_memories needs a phrase",
                "steam_delete_all_memories needs a phrase",
            ),
            // Only whole words: longer identifiers are something else.
            (
                "get_games get_game_id my_get_game",
                "get_games get_game_id my_get_game",
            ),
            ("Spiele für get_game: «ß»", "Spiele für steam_get_game: «ß»"),
            ("nothing to see", "nothing to see"),
            ("", ""),
        ] {
            assert_eq!(prefixed.in_text(text), expected, "{text:?}");
        }
        // Unchanged text is not copied.
        assert!(matches!(
            prefixed.in_text("nothing to see"),
            Cow::Borrowed(_)
        ));
        // A prefix that is not made of word characters works the same.
        assert_eq!(names("s-").in_text("use get_game"), "use s-get_game");
    }

    #[test]
    fn without_a_prefix_nothing_changes() {
        let plain = names("");
        let text = "Call get_game, then save_memory.";
        assert!(matches!(plain.in_text(text), Cow::Borrowed(same) if same == text));
        let tool = Tool::new(
            "get_game",
            "See save_memory.",
            object!({ "type": "object", "description": "like get_game" }),
        );
        assert_eq!(plain.listed(tool.clone()), tool);
        let mut result = CallToolResult::success(vec![ContentBlock::text("get_game")]);
        let before = result.clone();
        plain.translate_result(&mut result);
        assert_eq!(result, before);
    }

    #[test]
    fn a_listed_tool_carries_the_prefix_in_name_and_prose_only() {
        let schema = object!({
            "type": "object",
            "description": "Arguments of get_game.",
            "properties": {
                "save_memory": {
                    "type": "string",
                    "description": "An id from save_memory.",
                    "enum": ["get_game"],
                    "default": "get_game"
                },
                "description": { "type": "string", "description": "Not get_game." }
            },
            "anyOf": [{ "description": "or delete_all_memories" }]
        });
        let tool = Tool::new(
            "get_game",
            "Details. For advice use save_memory.",
            schema.clone(),
        )
        .with_raw_output_schema(schema.into());
        let listed = names("steam_").listed(tool);
        assert_eq!(listed.name, "steam_get_game");
        assert_eq!(
            listed.description.as_deref(),
            Some("Details. For advice use steam_save_memory.")
        );
        let expected = serde_json::json!({
            "type": "object",
            "description": "Arguments of steam_get_game.",
            "properties": {
                "save_memory": {
                    "type": "string",
                    "description": "An id from steam_save_memory.",
                    "enum": ["get_game"],
                    "default": "get_game"
                },
                "description": { "type": "string", "description": "Not steam_get_game." }
            },
            "anyOf": [{ "description": "or steam_delete_all_memories" }]
        });
        assert_eq!(Value::Object((*listed.input_schema).clone()), expected);
        let output = listed.output_schema.expect("output schema");
        assert_eq!(Value::Object((*output).clone()), expected);
    }

    #[test]
    fn results_are_translated_in_their_text_and_nowhere_else() {
        let prefixed = names("steam_");
        let mut result = CallToolResult::success(vec![ContentBlock::text(
            "Invalid arguments for save_memory: see get_game.",
        )]);
        result.structured_content = Some(serde_json::json!({ "note": "get_game" }));
        prefixed.translate_result(&mut result);
        assert_eq!(
            result.content[0].as_text().map(|text| text.text.as_str()),
            Some("Invalid arguments for steam_save_memory: see steam_get_game.")
        );
        assert_eq!(
            result.structured_content,
            Some(serde_json::json!({ "note": "get_game" }))
        );

        let mut stored = object!({
            "resultType": "complete",
            "content": [
                { "type": "text", "text": "Run get_game next." },
                { "type": "image", "data": "get_game", "mimeType": "image/png" }
            ],
            "structuredContent": { "note": "get_game" }
        });
        prefixed.translate_result_json(&mut stored);
        assert_eq!(stored["content"][0]["text"], "Run steam_get_game next.");
        assert_eq!(stored["content"][1]["data"], "get_game");
        assert_eq!(stored["structuredContent"]["note"], "get_game");
    }
}
