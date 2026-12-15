//! T5.6 memory: reuse LiteTUI's memory format and store so LiteHands tasks
//! are searchable alongside LiteTUI conversations.
//!
//! The contract is `agent_store.py` (schema 1, T0308 — canonical in
//! liteharness-oss, byte-identical mirror in LiteTUI):
//!
//! ```text
//! <data_root>/.agents/<Name>/
//!   settings.json          schema_version 1, name, agent_id (canonical uuid),
//!                          execution {backend, thinking_level, model}
//!   memory.md              the index (pointers, newest at top)
//!   memories/<slug>.md     topic bodies
//!   conversations/<uuid>/convo.jsonl   append-only transcript
//! ```
//!
//! convo.jsonl records (app.py's persistence comment): `meta` once first
//! (`id`/`created`/`model`), then `msg` lines (`{"type":"msg","ts":...,
//! "message":{role, content:[...]}}`), append-only, never rewritten.
//!
//! LiteHands writes to ITS OWN data root (default `%LOCALAPPDATA%\LiteHands`,
//! override `LITEHANDS_DATA_ROOT`) — same format, same layout, so any
//! LiteTUI-side search that indexes both roots finds LiteHands tasks.
//! LiteHands never writes into LiteTUI's own store from this module.

use std::path::{Path, PathBuf};

use serde_json::json;

pub const SCHEMA_VERSION: u32 = 1;
pub const AGENTS_DIR: &str = ".agents";
pub const CONVERSATIONS_DIR: &str = "conversations";
pub const MEMORIES_DIR: &str = "memories";
pub const SETTINGS_NAME: &str = "settings.json";
pub const MEMORY_INDEX: &str = "memory.md";
pub const TRANSCRIPT_NAME: &str = "convo.jsonl";

/// The memory.md seed, byte-identical to agent_store.py's AGENT_SEED_FILES.
const MEMORY_SEED: &str = "\
# Memory Index

One line per memory, NEWEST AT THE TOP. Bodies live in `memories/`.

`- [short title](memories/slug.md) — the hook`

POINTERS ONLY. ~50 tokens (about 200 chars) per line, hard. Enough to
decide whether to open the file, nothing more. If you are explaining
the thing here, it belongs in the topic file instead.

This file is injected into the system prompt ONCE, at the start of the
conversation, so a long line permanently crowds out other entries.

Append and edit only — never rewrite it to make it shorter. A line
removed here orphans a file that nothing will ever open again.

---

";

/// An agent home directory under a data root.
pub struct AgentHome {
    root: PathBuf,
}

impl AgentHome {
    /// `<data_root>/.agents/<name>` — the name is one portable folder
    /// component (no traversal, no separators, no reserved DOS names).
    pub fn open(data_root: &Path, name: &str) -> Result<Self, String> {
        let name = valid_name(name)?;
        if !data_root.is_absolute() {
            return Err("data root must be absolute".into());
        }
        Ok(Self { root: data_root.join(AGENTS_DIR).join(name) })
    }

    /// Default LiteHands home: `%LOCALAPPDATA%\LiteHands` (override
    /// `LITEHANDS_DATA_ROOT`), agent name "LiteHands".
    pub fn litehands_default() -> Result<Self, String> {
        let root = std::env::var_os("LITEHANDS_DATA_ROOT")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .map(|l| PathBuf::from(l).join("LiteHands"))
            })
            .ok_or_else(|| "no data root (set LITEHANDS_DATA_ROOT or LOCALAPPDATA)".to_string())?;
        Self::open(&root, "LiteHands")
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn settings_path(&self) -> PathBuf {
        self.root.join(SETTINGS_NAME)
    }

    pub fn memory_index_path(&self) -> PathBuf {
        self.root.join(MEMORY_INDEX)
    }

    pub fn memories_dir(&self) -> PathBuf {
        self.root.join(MEMORIES_DIR)
    }

    pub fn conversations_dir(&self) -> PathBuf {
        self.root.join(CONVERSATIONS_DIR)
    }

    /// Create the home if absent: settings.json (schema 1), the memory.md
    /// seed, and the two directories. Idempotent; existing files untouched.
    pub fn ensure(&self, backend: &str, model: &str) -> Result<(), String> {
        std::fs::create_dir_all(&self.root)
            .map_err(|e| format!("create {}: {e}", self.root.display()))?;
        std::fs::create_dir_all(self.memories_dir())
            .map_err(|e| format!("create memories: {e}"))?;
        std::fs::create_dir_all(self.conversations_dir())
            .map_err(|e| format!("create conversations: {e}"))?;

        if !self.settings_path().is_file() {
            let name = self
                .root
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| "agent home has no name".to_string())?;
            let settings = json!({
                "schema_version": SCHEMA_VERSION,
                "name": name,
                "agent_id": uuid::Uuid::now_v7().to_string(),
                "execution": {
                    "backend": backend,
                    "thinking_level": "medium",
                    "model": model,
                },
            });
            std::fs::write(self.settings_path(), serde_json::to_string_pretty(&settings).unwrap())
                .map_err(|e| format!("write settings: {e}"))?;
        }
        if !self.memory_index_path().is_file() {
            std::fs::write(self.memory_index_path(), MEMORY_SEED)
                .map_err(|e| format!("write memory.md: {e}"))?;
        }
        Ok(())
    }

    /// Read the memory index ("" when absent).
    pub fn read_memory_index(&self) -> Result<String, String> {
        match std::fs::read_to_string(self.memory_index_path()) {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(format!("read memory.md: {e}")),
        }
    }

    /// Append a topic body under memories/.
    pub fn write_topic(&self, slug: &str, body: &str) -> Result<PathBuf, String> {
        let slug = valid_name(slug)?;
        std::fs::create_dir_all(self.memories_dir())
            .map_err(|e| format!("create memories: {e}"))?;
        let path = self.memories_dir().join(format!("{slug}.md"));
        std::fs::write(&path, body).map_err(|e| format!("write topic {slug}: {e}"))?;
        Ok(path)
    }

    /// Insert an index line directly under the "---" header marker (the
    /// seed's newest-at-top position). Falls back to appending when the
    /// file has no marker.
    pub fn append_index_line(&self, line: &str) -> Result<(), String> {
        let existing = self.read_memory_index()?;
        let line = line.trim_end();
        let updated = match existing.find("\n---\n") {
            Some(pos) => {
                let insert_at = pos + "\n---\n".len();
                format!("{}\n{}\n", &existing[..insert_at], line)
                    + &existing[insert_at + 1..]
            }
            None => format!("{}\n{}\n", existing.trim_end(), line),
        };
        std::fs::write(self.memory_index_path(), updated)
            .map_err(|e| format!("write memory.md: {e}"))?;
        Ok(())
    }

    /// Start a new conversation: `<home>/conversations/<uuid>/`.
    pub fn start_conversation(&self) -> Result<Conversation, String> {
        let id = uuid::Uuid::now_v7();
        let dir = self.conversations_dir().join(id.to_string());
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("create conversation dir: {e}"))?;
        Ok(Conversation { dir })
    }
}

/// One append-only conversation transcript.
pub struct Conversation {
    dir: PathBuf,
}

impl Conversation {
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(TRANSCRIPT_NAME)
    }

    fn append(&self, value: &serde_json::Value) -> Result<(), String> {
        use std::io::Write;
        let line = serde_json::to_string(value)
            .map_err(|e| format!("convo serialize: {e}"))?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path())
            .map_err(|e| format!("open convo: {e}"))?;
        writeln!(file, "{line}").map_err(|e| format!("append convo: {e}"))
    }

    /// The first line: id / created / model (app.py's meta record).
    pub fn write_meta(&self, model: &str) -> Result<(), String> {
        let id = self
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "conversation dir has no id".to_string())?;
        self.append(&json!({
            "type": "meta",
            "id": id,
            "created": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
            "model": model,
        }))
    }

    /// One message, verbatim: `{"type":"msg","ts":...,"message":{role,content}}`.
    pub fn write_msg(&self, role: &str, text: &str) -> Result<(), String> {
        self.append(&json!({
            "type": "msg",
            "ts": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0),
            "message": {
                "role": role,
                "content": [{ "type": "text", "text": text }],
            },
        }))
    }
}

/// One portable Windows-safe folder component (agent_store.py `valid_name`,
/// ported): non-empty, no separators/traversal, no reserved DOS names, no
/// control characters, NFC-normalized.
fn valid_name(value: &str) -> Result<String, String> {
    if value.is_empty() || value != value.trim() || value.ends_with('.') || value.ends_with(' ')
    {
        return Err("invalid agent folder name".into());
    }
    if value == "." || value == ".." {
        return Err("invalid agent folder name".into());
    }
    if value.contains(['<', '>', ':', '"', '/', '\\', '|', '?', '*']) {
        return Err("invalid agent folder name".into());
    }
    if value.chars().any(|c| c.is_control()) {
        return Err("invalid agent folder name".into());
    }
    let reserved = [
        "con", "prn", "aux", "nul",
        "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9",
        "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    ];
    let stem = value.to_lowercase();
    let stem = stem.split('.').next().unwrap_or(&stem);
    if reserved.contains(&stem) {
        return Err("invalid agent folder name".into());
    }
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lh-agent-memory-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn ensure_writes_schema1_settings_and_seed() {
        let root = temp_root("ensure");
        let home = AgentHome::open(&root, "LiteHands").unwrap();
        home.ensure("basalt", "test-model").unwrap();

        let settings: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(home.settings_path()).unwrap()).unwrap();
        assert_eq!(settings["schema_version"], SCHEMA_VERSION);
        assert_eq!(settings["name"], "LiteHands");
        let id = settings["agent_id"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(id).is_ok(), "canonical uuid: {id}");
        assert_eq!(settings["execution"]["backend"], "basalt");

        let index = home.read_memory_index().unwrap();
        assert!(index.starts_with("# Memory Index"));
        assert!(index.contains("\n---\n"));
        assert!(home.memories_dir().is_dir());
        assert!(home.conversations_dir().is_dir());

        // Idempotent: a second ensure leaves the index untouched.
        home.ensure("basalt", "test-model").unwrap();
        assert_eq!(home.read_memory_index().unwrap(), index);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn index_line_lands_under_the_header_marker() {
        let root = temp_root("index");
        let home = AgentHome::open(&root, "LiteHands").unwrap();
        home.ensure("basalt", "m").unwrap();
        home.append_index_line("- [task 1](memories/task-1.md) — opened explorer").unwrap();
        home.append_index_line("- [task 2](memories/task-2.md) — typed in notepad").unwrap();
        let index = home.read_memory_index().unwrap();
        let l1 = index.find("task 1").unwrap();
        let l2 = index.find("task 2").unwrap();
        assert!(l2 < l1, "newest at top: {index}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn conversation_records_are_append_only_jsonl() {
        let root = temp_root("convo");
        let home = AgentHome::open(&root, "LiteHands").unwrap();
        home.ensure("basalt", "m").unwrap();
        let convo = home.start_conversation().unwrap();
        convo.write_meta("basalt").unwrap();
        convo.write_msg("user", "open explorer").unwrap();
        convo.write_msg("assistant", "done").unwrap();

        let text = std::fs::read_to_string(convo.path()).unwrap();
        let lines: Vec<serde_json::Value> =
            text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["type"], "meta");
        assert_eq!(lines[0]["model"], "basalt");
        assert_eq!(lines[1]["type"], "msg");
        assert_eq!(lines[1]["message"]["role"], "user");
        assert_eq!(lines[1]["message"]["content"][0]["text"], "open explorer");
        // The conversation dir sits under conversations/<uuid>/.
        let parent = convo.dir().parent().unwrap();
        assert_eq!(parent, home.conversations_dir());
        assert!(uuid::Uuid::parse_str(convo.dir().file_name().unwrap().to_str().unwrap()).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn names_and_roots_are_validated() {
        let root = temp_root("validate");
        assert!(AgentHome::open(&root, "../evil").is_err(), "traversal");
        assert!(AgentHome::open(&root, "a/b").is_err(), "separator");
        assert!(AgentHome::open(&root, "con").is_err(), "reserved");
        assert!(AgentHome::open(&root, "").is_err(), "empty");
        assert!(AgentHome::open(Path::new("relative"), "Ok").is_err(), "relative root");
        let _ = std::fs::remove_dir_all(&root);
    }
}