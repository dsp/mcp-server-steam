//! Skills (extension `io.modelcontextprotocol/skills`): the workflows and
//! etiquette that tool descriptions are too short for.
//!
//! The skills live in `skills/` at the repository root, where clients that
//! load Agent Skills from disk can use them directly. This module embeds
//! the same files in the binary and serves them three ways:
//!
//! - `skills/list` and `skills/get`, for clients that implement the
//!   extension: one entry per skill with its frontmatter and a manifest of
//!   its files (URI, SHA-256 digest, size);
//! - `resources/read` on `skill://<name>/SKILL.md`, which is how every
//!   client, extension or not, gets the bytes;
//! - a resource template, `skill://{name}/SKILL.md`, whose description
//!   names the skills, so a client without the extension can find them.
//!
//! The client declares nothing for this extension, so none of it depends
//! on the request. A client verifies what it reads against the manifest:
//! the bytes served are exactly the bytes hashed, and the listed
//! frontmatter is what a YAML parser makes of the file's own header.
//!
//! The skills are deliberately not entries of `resources/list`. That list
//! is the user's own data (profile, memories, taste), which is what a
//! client offers to attach to a conversation. The guidance in the skills
//! reaches a client without the extension through the server instructions
//! and the prompts, which are written to agree with them.
//!
//! rmcp's own catalog (`skills-fs`) reads a directory at run time; this
//! one is built from embedded strings on the SDK's model types, so the
//! binary stays self-contained. Each skill is a single `SKILL.md`, which is
//! why `resources/directory/read` is not offered.
//!
//! The files name tools as they are registered. Where an operator set a
//! tool prefix (see [`crate::tool_prefix`]), a skill is served naming the
//! tools as the client lists them, and its manifest describes those bytes:
//! size and digest are computed from the text that is served.

use std::borrow::Cow;

use rmcp::model::{
    CacheScope, ReadResourceResult, ResourceContents, ResourceTemplate, Skill, SkillFrontmatter,
    SkillResource, SkillResources,
};

use crate::tool_prefix::ToolNames;

const MARKDOWN: &str = "text/markdown";

/// The longest `description` the Agent Skills format allows, in characters.
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 1024;

/// Skills change only with a new server version.
const SKILL_TTL_MS: u64 = 5 * 60 * 1000;

/// `(directory name, SKILL.md)` of every skill shipped with the server.
pub(crate) const EMBEDDED: [(&str, &str); 4] = [
    (
        "steam-buy-advice",
        include_str!("../../../skills/steam-buy-advice/SKILL.md"),
    ),
    (
        "steam-recommendations",
        include_str!("../../../skills/steam-recommendations/SKILL.md"),
    ),
    (
        "steam-memories",
        include_str!("../../../skills/steam-memories/SKILL.md"),
    ),
    (
        "steam-backlog-review",
        include_str!("../../../skills/steam-backlog-review/SKILL.md"),
    ),
];

struct Entry {
    skill: Skill,
    /// The file, byte for byte as hashed.
    text: Cow<'static, str>,
}

/// The skills this server serves.
pub(crate) struct SkillCatalog {
    entries: Vec<Entry>,
}

impl SkillCatalog {
    /// The skills compiled into the binary, naming the tools as `names`
    /// has them. A skill that does not pass validation is left out and
    /// logged; the tests keep that from happening to a shipped one.
    pub(crate) fn embedded(names: &ToolNames) -> Self {
        let entries = EMBEDDED
            .iter()
            .filter_map(
                |(directory, text)| match entry(directory, names.in_text(text)) {
                    Ok(entry) => Some(entry),
                    Err(problem) => {
                        tracing::error!(skill = directory, %problem, "embedded skill is invalid");
                        None
                    }
                },
            )
            .collect();
        SkillCatalog { entries }
    }

    /// Every skill, for `skills/list`.
    pub(crate) fn list(&self) -> Vec<Skill> {
        self.entries
            .iter()
            .map(|entry| entry.skill.clone())
            .collect()
    }

    /// One skill by the URI of its `SKILL.md`, for `skills/get`.
    pub(crate) fn get(&self, uri: &str) -> Option<Skill> {
        self.entries
            .iter()
            .find(|entry| entry.skill.uri == uri)
            .map(|entry| entry.skill.clone())
    }

    /// The skills as a resource template, for `resources/templates/list`:
    /// how a client without the extension learns that they exist and what
    /// they are called.
    pub(crate) fn template(&self) -> ResourceTemplate {
        let names: Vec<&str> = self
            .entries
            .iter()
            .map(|entry| entry.skill.name())
            .collect();
        ResourceTemplate::new("skill://{name}/SKILL.md", "skill")
            .with_title("Skill")
            .with_description(format!(
                "How to use this server well, as Agent Skills. `name` is one of: {}.",
                names.join(", ")
            ))
            .with_mime_type(MARKDOWN)
    }

    /// The bytes of a skill file, for `resources/read`; `None` when `uri`
    /// is not one. The same for every user, hence publicly cacheable.
    pub(crate) fn read(&self, uri: &str) -> Option<ReadResourceResult> {
        let entry = self.entries.iter().find(|entry| entry.skill.uri == uri)?;
        let contents = ResourceContents::text(&*entry.text, uri).with_mime_type(MARKDOWN);
        Some(
            ReadResourceResult::new(vec![contents])
                .with_ttl_ms(SKILL_TTL_MS)
                .with_cache_scope(CacheScope::Public),
        )
    }
}

/// How long clients may reuse `skills/list` and `skills/get`.
pub(crate) const fn ttl_ms() -> u64 {
    SKILL_TTL_MS
}

fn entry(directory: &str, text: Cow<'static, str>) -> Result<Entry, String> {
    let frontmatter = parse_frontmatter(&text)?;
    if frontmatter.name != directory {
        return Err(format!(
            "frontmatter name `{}` differs from the directory name",
            frontmatter.name
        ));
    }
    let description_chars = frontmatter.description.chars().count();
    if description_chars == 0 || description_chars > MAX_DESCRIPTION_CHARS {
        return Err(format!(
            "description has {description_chars} characters; 1 to {MAX_DESCRIPTION_CHARS} are \
             allowed"
        ));
    }
    let uri = format!("skill://{directory}/SKILL.md");
    let files = vec![SkillResource::from_bytes(&uri, text.as_bytes())];
    let skill = Skill::new(uri, frontmatter, SkillResources::Files(files));
    // Name syntax, name against URI, manifest completeness, digest form.
    skill.validate().map_err(|error| error.to_string())?;
    Ok(Entry { skill, text })
}

/// Reads the YAML frontmatter of a `SKILL.md`.
///
/// Understands the subset the shipped skills use, and refuses everything
/// else rather than guess: top-level `key: value` pairs whose value is a
/// plain single-line string or a block scalar (`>`, `>-`, `|`, `|-`). The
/// listing must say exactly what a client's YAML parser reads from the
/// file, so a construct this function could get wrong is an error.
pub(crate) fn parse_frontmatter(text: &str) -> Result<SkillFrontmatter, String> {
    let mut lines = text.lines();
    if lines.next() != Some("---") {
        return Err("the file does not start with a `---` line".to_owned());
    }
    let mut header = Vec::new();
    let mut closed = false;
    for line in lines {
        if line == "---" {
            closed = true;
            break;
        }
        header.push(line);
    }
    if !closed {
        return Err("the frontmatter has no closing `---` line".to_owned());
    }

    // Whitespace is where YAML is subtle: a tab can start a comment or end
    // a key, and trailing or stray spaces are content in one place and
    // nothing in another. None of the shipped files needs any of it, so
    // none of it is read: no tab, no carriage return, no line that ends
    // in a space. A blank line is then an empty one.
    for line in &header {
        if line.contains(['\t', '\r']) {
            return Err(format!("tabs are not supported in frontmatter: `{line}`"));
        }
        if line.ends_with(' ') {
            return Err(format!("trailing space in frontmatter line: `{line}`"));
        }
    }

    let mut name = None;
    let mut description = None;
    let mut extra = Vec::new();
    let mut index = 0;
    while index < header.len() {
        let line = header[index];
        index += 1;
        if line.is_empty() {
            continue;
        }
        if line.starts_with([' ', '#']) {
            return Err(format!("unsupported frontmatter line: `{line}`"));
        }
        // A key ends at a colon followed by a space. `name:demo` is one
        // plain string in YAML, not a key and a value.
        let (key, rest) = line
            .split_once(": ")
            .ok_or_else(|| format!("expected `key: value`, found `{line}`"))?;
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
            return Err(format!("unsupported frontmatter key `{key}`"));
        }
        // Only spaces are stripped, as YAML does: any other whitespace
        // (a no-break space) is part of the value.
        let rest = rest.trim_start_matches(' ');
        let value = match rest {
            ">" | ">-" | "|" | "|-" => {
                let start = index;
                while index < header.len()
                    && (header[index].starts_with(' ') || header[index].is_empty())
                {
                    index += 1;
                }
                block_scalar(rest, &header[start..index])?
            }
            plain => plain_scalar(plain)?,
        };
        match key {
            "name" if name.is_none() => name = Some(value),
            "description" if description.is_none() => description = Some(value),
            "name" | "description" => return Err(format!("`{key}` appears twice")),
            other => extra.push((other.to_owned(), value)),
        }
    }

    let mut frontmatter = SkillFrontmatter::new(
        name.ok_or("the frontmatter has no `name`")?,
        description.ok_or("the frontmatter has no `description`")?,
    );
    for (key, value) in extra {
        if frontmatter.extra.contains_key(&key) {
            return Err(format!("`{key}` appears twice"));
        }
        frontmatter = frontmatter.with_field(key, value);
    }
    Ok(frontmatter)
}

/// A plain (unquoted) single-line scalar that YAML reads as a string
/// identical to its text.
fn plain_scalar(text: &str) -> Result<String, String> {
    let unsupported = || format!("unsupported frontmatter value `{text}`; use a `>-` block");
    let first = text.chars().next().ok_or_else(unsupported)?;
    // A leading letter rules out numbers, quotes, flow collections, anchors,
    // tags and the other indicators; the words below are YAML booleans and
    // nulls in one schema or another.
    let is_string = first.is_ascii_alphabetic()
        && !text.contains(": ")
        && !text.contains(" #")
        && !text.ends_with(':')
        && !text.chars().any(char::is_control)
        && !matches!(
            text.to_ascii_lowercase().as_str(),
            "true" | "false" | "null" | "yes" | "no" | "on" | "off" | "y" | "n"
        );
    if is_string {
        Ok(text.to_owned())
    } else {
        Err(unsupported())
    }
}

/// A folded (`>`) or literal (`|`) block scalar of evenly indented lines.
fn block_scalar(indicator: &str, lines: &[&str]) -> Result<String, String> {
    // The caller has refused lines that end in a space, so a line without
    // text is an empty line. (A line of spaces longer than the indentation
    // would be content to YAML, which is why it is not accepted as blank.)
    let indent = lines
        .iter()
        .find(|line| !line.is_empty())
        .map(|line| line.len() - line.trim_start_matches(' ').len())
        .ok_or("empty block scalar")?;
    let mut body = Vec::with_capacity(lines.len());
    for line in lines {
        if line.is_empty() {
            body.push("");
            continue;
        }
        let content = line
            .get(indent..)
            .filter(|_| line.bytes().take(indent).all(|b| b == b' '))
            .ok_or_else(|| format!("unevenly indented block line: `{line}`"))?;
        if content.starts_with([' ', '\t']) {
            // More-indented lines keep their line breaks when folded.
            return Err(format!("unsupported indentation in block line: `{line}`"));
        }
        body.push(content);
    }
    while body.last() == Some(&"") {
        body.pop();
    }
    let mut value = String::new();
    if indicator.starts_with('|') {
        value = body.join("\n");
    } else {
        // Folding: a line break between two text lines becomes a space, and
        // each empty line becomes a line break.
        let mut previous_was_text = false;
        for line in body {
            if line.is_empty() {
                value.push('\n');
                previous_was_text = false;
            } else {
                if previous_was_text {
                    value.push(' ');
                }
                value.push_str(line);
                previous_was_text = true;
            }
        }
    }
    if !indicator.ends_with('-') {
        value.push('\n');
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::sha256_digest;

    #[test]
    fn every_embedded_skill_is_served() {
        let catalog = SkillCatalog::embedded(&ToolNames::default());
        let names: Vec<String> = catalog
            .list()
            .iter()
            .map(|skill| skill.name().to_owned())
            .collect();
        let directories: Vec<&str> = EMBEDDED.iter().map(|(directory, _)| *directory).collect();
        assert_eq!(names, directories);
    }

    #[test]
    fn manifests_describe_the_bytes_served() {
        let catalog = SkillCatalog::embedded(&ToolNames::default());
        for skill in catalog.list() {
            let SkillResources::Files(files) = &skill.resources else {
                panic!("{} has a file manifest", skill.uri);
            };
            assert_eq!(files.len(), 1, "{}", skill.uri);
            assert_eq!(files[0].uri, skill.uri);
            let read = catalog.read(&skill.uri).expect("readable");
            let ResourceContents::TextResourceContents {
                text, mime_type, ..
            } = &read.contents[0]
            else {
                panic!("text contents");
            };
            assert_eq!(mime_type.as_deref(), Some(MARKDOWN));
            assert_eq!(files[0].size, text.len() as u64);
            assert_eq!(files[0].digest, sha256_digest(text.as_bytes()));
            assert_eq!(catalog.get(&skill.uri), Some(skill.clone()));
        }
        assert!(catalog.get("skill://nope/SKILL.md").is_none());
        assert!(catalog.read("skill://steam-memories").is_none());
        assert!(catalog.read("skill://steam-memories/other.md").is_none());
    }

    #[test]
    fn frontmatter_scalars_are_read_as_yaml_reads_them() {
        let parsed = parse_frontmatter(
            "---\nname: demo-skill\ndescription: >-\n  First line\n  second line.\n\n  New \
             paragraph.\nlicense: MIT\n---\n\n# Body\nname: not-this\n",
        )
        .expect("valid frontmatter");
        assert_eq!(parsed.name, "demo-skill");
        assert_eq!(
            parsed.description,
            "First line second line.\nNew paragraph."
        );
        assert_eq!(parsed.extra["license"], "MIT");

        let literal = parse_frontmatter("---\nname: a\ndescription: |\n  one\n  two\n---\n")
            .expect("literal block");
        assert_eq!(literal.description, "one\ntwo\n");
        let folded = parse_frontmatter("---\nname: a\ndescription: >\n  one\n  two\n---\n")
            .expect("folded block");
        assert_eq!(folded.description, "one two\n");
    }

    #[test]
    fn frontmatter_this_parser_could_misread_is_refused() {
        for bad in [
            "name: a\ndescription: b\n",
            "---\nname: a\ndescription: b\n",
            "---\nname: a\n---\n",
            "---\ndescription: b\n---\n",
            "---\nname: a\nname: b\ndescription: c\n---\n",
            "---\nname: a\ndescription: \"quoted\"\n---\n",
            "---\nname: a\ndescription: true\n---\n",
            "---\nname: a\ndescription: 12\n---\n",
            "---\nname: a\ndescription: has: colon\n---\n",
            "---\nname: a\ndescription: has #comment\n---\n",
            "---\nname: a\ndescription: [list]\n---\n",
            "---\nname: a\ndescription: b\nmetadata:\n  author: x\n---\n",
            "---\nname: a\ndescription: >-\n  one\n    indented\n---\n",
            "---\nname: a\ndescription:\n---\n",
            // Each of these a YAML parser reads differently from how a
            // naive `key: value` reader would, or not at all.
            // No space after the colon: one plain string, not a mapping.
            "---\nname:demo\ndescription:Text here\n---\n",
            "---\nname: demo\ndescription:Text here\n---\n",
            // A tab starts a comment, or makes the colon a mapping.
            "---\nname: demo\ndescription: Use this\t# internal note\n---\n",
            "---\nname: demo\ndescription: Use this:\tthen that\n---\n",
            "---\nname:\tdemo\ndescription: Text\n---\n",
            "---\nname: demo\ndescription: >-\n\tText\n---\n",
            // A line of spaces longer than the indentation is content.
            "---\nname: demo\ndescription: >-\n  one\n     \n  two\n---\n",
            "---\nname: demo\ndescription: >-\n  one \n  two\n---\n",
            "---\nname: demo \ndescription: Text\n---\n",
            // The end of the document, then another one.
            "---\nname: demo\ndescription: Text\n...\nname: other\n---\n",
            // Indicators this reader does not implement.
            "---\nname: demo\ndescription: >+\n  Text\n---\n",
            "---\nname: demo\ndescription: |2\n  Text\n---\n",
            "---\nname: demo\ndescription: &a Text\n---\n",
            "---\nname: demo\ndescription: one\n  two\n---\n",
            "---\nname: demo\ndescription: Yes\n---\n",
            "---\nname: demo\ndescription: ~\n---\n",
        ] {
            assert!(parse_frontmatter(bad).is_err(), "{bad:?}");
        }
    }

    /// Whitespace other than a space is part of a value, as in YAML, and
    /// never silently dropped.
    #[test]
    fn only_spaces_are_stripped_from_values() {
        let parsed = parse_frontmatter("---\nname: demo\ndescription:   Text\u{00A0}\n---\n")
            .expect("valid");
        assert_eq!(parsed.description, "Text\u{00A0}");
        assert!(
            parse_frontmatter("---\nname: demo\ndescription: \u{00A0}\n---\n").is_err(),
            "a value that is only a no-break space is not a plain string here"
        );
    }

    /// What a strict YAML parser reads from the frontmatter of each shipped
    /// skill, written out. This reader must read exactly the same. When a
    /// skill's frontmatter changes, change this table to what a YAML parser
    /// reads from the new file, not to what this reader returns.
    #[test]
    fn the_shipped_skills_are_read_as_a_yaml_parser_reads_them() {
        const EXPECTED: [(&str, &str); 4] = [
            (
                "steam-buy-advice",
                "Decide whether the user should buy a Steam game now, wait for a sale, or skip \
                 it. Use when the user asks \"should I buy X\", \"is X worth it\", \"is this a \
                 good price\", compares games to buy, or asks about a sale price.",
            ),
            (
                "steam-recommendations",
                "Recommend Steam games to play or buy, tailored to the user's library, taste and \
                 saved preferences. Use when the user asks what to play next, what to buy, for \
                 games like another game, for something for a particular mood, or for current \
                 deals worth their attention.",
            ),
            (
                "steam-memories",
                "Save, review and correct the long-term gaming preferences the Steam server \
                 remembers about the user. Use when the user states a lasting preference, \
                 budget, platform or opinion about a game, asks what you remember about their \
                 taste, wants to change or delete a remembered preference, or asks why something \
                 was or was not recommended.",
            ),
            (
                "steam-backlog-review",
                "Review the user's Steam library and play history: what they play most, what \
                 they stopped playing, how big their backlog is and what in it is worth playing. \
                 Use when the user asks about their library, playtime, gaming habits, backlog, \
                 \"what have I been playing\", or wants a summary of their Steam account.",
            ),
        ];
        assert_eq!(EMBEDDED.len(), EXPECTED.len());
        for (directory, text) in EMBEDDED {
            let parsed = parse_frontmatter(text).expect("valid frontmatter");
            let (_, description) = EXPECTED
                .iter()
                .find(|(name, _)| *name == directory)
                .unwrap_or_else(|| panic!("{directory} is in the table"));
            assert_eq!(parsed.name, *directory);
            assert_eq!(parsed.description, *description, "{directory}");
            assert!(parsed.extra.is_empty(), "{directory} has no other field");
        }
    }

    #[test]
    fn entries_are_validated() {
        let ok = "---\nname: demo\ndescription: Does things.\n---\nBody\n";
        assert!(entry("demo", ok.into()).is_ok());
        assert!(
            entry("other", ok.into()).is_err(),
            "name must match the directory"
        );
        let upper = "---\nname: Demo\ndescription: Does things.\n---\n";
        assert!(entry("Demo", upper.into()).is_err(), "names are lower case");
        let long = format!(
            "---\nname: demo\ndescription: {}\n---\n",
            "x".repeat(MAX_DESCRIPTION_CHARS + 1)
        );
        assert!(
            entry("demo", long.into()).is_err(),
            "description is too long"
        );
    }

    /// Under a tool prefix the skills name the tools as the client lists
    /// them, and what is listed still describes the bytes that are read.
    #[test]
    fn a_tool_prefix_reaches_the_skills_and_their_manifests() {
        let tools = [
            "get_buy_advice",
            "save_memory",
            "list_memories",
            "get_library",
        ];
        let names = ToolNames::new("steam_".parse().expect("prefix"), tools.map(str::to_owned));
        let plain = SkillCatalog::embedded(&ToolNames::default());
        let prefixed = SkillCatalog::embedded(&names);
        assert_eq!(prefixed.list().len(), EMBEDDED.len());
        let read = |catalog: &SkillCatalog, uri: &str| {
            let read = catalog.read(uri).expect("readable");
            let ResourceContents::TextResourceContents { text, .. } = &read.contents[0] else {
                panic!("text contents");
            };
            text.clone()
        };
        let mut mentions = 0;
        for (skill, original) in prefixed.list().iter().zip(plain.list()) {
            let text = read(&prefixed, &skill.uri);
            // The frontmatter names no tool, so the listing is unchanged.
            assert_eq!(skill.name(), original.name());
            assert_eq!(skill.frontmatter, original.frontmatter);
            for tool in tools {
                mentions += text.matches(&format!("`steam_{tool}`")).count();
                assert!(
                    !text.contains(&format!("`{tool}`")),
                    "{}: {tool}",
                    skill.uri
                );
            }
            assert_eq!(text, names.in_text(&read(&plain, &skill.uri)));
            let SkillResources::Files(files) = &skill.resources else {
                panic!("{} has a file manifest", skill.uri);
            };
            assert_eq!(files[0].size, text.len() as u64);
            assert_eq!(files[0].digest, sha256_digest(text.as_bytes()));
        }
        assert!(mentions >= 4, "the skills name tools: {mentions}");
        // Without a prefix the files are served as they are on disk.
        for (directory, text) in EMBEDDED {
            assert_eq!(read(&plain, &format!("skill://{directory}/SKILL.md")), text);
        }
    }
}
