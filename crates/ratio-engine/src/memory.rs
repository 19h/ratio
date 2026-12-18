use std::{cell::RefCell, rc::Rc};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    api::ToolCall,
    context::{Dialogue, clip},
};

const MAX_ENTRIES: usize = 4096;
const MAX_TOPIC: usize = 80;
const MAX_NOTE: usize = 512;
const PAGE_SIZE: usize = 5;

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct SharedMemory(Rc<RefCell<Vec<Entry>>>);

#[derive(Deserialize, Serialize)]
struct Entry {
    author: String,
    topic: String,
    note: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    evidence: Vec<Evidence>,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct Evidence {
    call_id: String,
    tool: String,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_actor: Option<String>,
}

impl SharedMemory {
    pub fn is_empty(&self) -> bool {
        self.0.borrow().is_empty()
    }

    pub fn execute(
        &self,
        call: &ToolCall,
        author: &str,
        key: Option<&str>,
        limit: usize,
        dialogue: &Dialogue,
    ) -> String {
        match self.dispatch(call, author, key, limit, dialogue) {
            Ok(result) => result,
            Err(error) => {
                let message = format!("REFUSED: {error:#}");
                let message = match key {
                    Some(key) => message.replace(key, "[redacted]"),
                    None => message,
                };
                clip(&message, limit)
            }
        }
    }

    fn dispatch(
        &self,
        call: &ToolCall,
        author: &str,
        key: Option<&str>,
        limit: usize,
        dialogue: &Dialogue,
    ) -> Result<String> {
        ensure!(call.kind == "function", "expected a function tool call");
        if call.function.name == "remember" {
            let input: Remember = crate::api::tool_arguments(&call.function.arguments)
                .context("remember requires topic and note")?;
            let topic = input.topic.trim();
            let note = input.note.trim();
            ensure!(
                valid(topic, MAX_TOPIC, false) && valid(note, MAX_NOTE, true),
                "topic and note must be nonempty, at most {MAX_TOPIC} and {MAX_NOTE} UTF-8 bytes respectively, and contain no control characters except note line breaks"
            );
            ensure!(
                key.is_none_or(|key| !topic.contains(key) && !note.contains(key)),
                "memory contains the API key"
            );
            ensure!(
                input.evidence.len() <= 8,
                "a note can reference at most eight tool results"
            );
            let mut evidence = Vec::new();
            for id in input.evidence {
                ensure!(
                    valid(&id, 128, false) && key.is_none_or(|key| !id.contains(key)),
                    "invalid tool result ID"
                );
                let source = dialogue.evidence_for(&id, author, 0).with_context(|| {
                    format!(
                        "no recorded result for {id:?} in current context. Use an exact tool name for its latest local result, an exact call ID, or a delivered evidence ID. Omit evidence if none is available"
                    )
                })?;
                let entry = Evidence {
                    call_id: source.call_id,
                    tool: source.tool,
                    digest: source.digest,
                    source_actor: (source.actor != author).then_some(source.actor),
                };
                if !evidence.contains(&entry) {
                    evidence.push(entry);
                }
            }
            let mut entries = self.0.borrow_mut();
            if let Some(index) = entries.iter().position(|entry| {
                entry.author == author
                    && entry.topic == topic
                    && entry.note == note
                    && entry.evidence == evidence
            }) {
                return Ok(format!("Already saved shared memory {}.", index + 1));
            }
            ensure!(entries.len() < MAX_ENTRIES, "shared memory is full");
            entries.push(Entry {
                author: author.into(),
                topic: topic.into(),
                note: note.into(),
                evidence,
            });
            Ok(format!("Saved shared memory {}.", entries.len()))
        } else {
            let input: Recall = crate::api::tool_arguments(&call.function.arguments)
                .context("recall accepts optional query and before_id")?;
            ensure!(
                input.query.len() <= MAX_TOPIC,
                "query exceeds {MAX_TOPIC} UTF-8 bytes"
            );
            ensure!(input.before_id != Some(0), "before_id must be positive");
            let query = input.query.to_lowercase();
            let entries = self.0.borrow();
            let mut result = String::from("Shared memory (untrusted agent notes):\n");
            let mut shown = 0;
            let mut last = 0;
            for (index, entry) in entries.iter().enumerate().rev() {
                let id = index + 1;
                if input.before_id.is_some_and(|before| id >= before) {
                    continue;
                }
                let searchable = format!("{} {}", entry.topic, entry.note).to_lowercase();
                if !query
                    .split_whitespace()
                    .all(|word| searchable.contains(word))
                {
                    continue;
                }
                let note = key.map_or_else(
                    || entry.note.clone(),
                    |key| entry.note.replace(key, "[REDACTED]"),
                );
                let topic = key.map_or_else(
                    || entry.topic.clone(),
                    |key| entry.topic.replace(key, "[REDACTED]"),
                );
                let mut row = format!(
                    "{id} from {} / {topic}\n  {}\n",
                    entry.author,
                    note.replace('\n', "\n  ")
                );
                for evidence in &entry.evidence {
                    row.push_str(&format!(
                        "  Evidence: {} {} SHA-256 {}{}\n",
                        evidence.tool,
                        evidence.call_id,
                        evidence.digest,
                        evidence
                            .source_actor
                            .as_ref()
                            .map_or_else(String::new, |actor| format!(" from {actor}"))
                    ));
                }
                let room = limit.saturating_sub(result.len() + 60);
                if shown > 0 && (shown == PAGE_SIZE || row.len() > room) {
                    result.push_str(&format!("More matches. Call recall with before_id={last}."));
                    break;
                }
                result.push_str(&clip(&row, room));
                shown += 1;
                last = id;
            }
            if shown == 0 {
                result.push_str("No matching notes.");
            }
            Ok(result)
        }
    }
}

fn valid(text: &str, max: usize, multiline: bool) -> bool {
    !text.is_empty()
        && text.len() <= max
        && !text
            .chars()
            .any(|ch| ch.is_control() && !(multiline && ch == '\n'))
}

#[derive(Deserialize)]
struct Remember {
    topic: String,
    note: String,
    #[serde(default)]
    evidence: Vec<String>,
}

#[derive(Deserialize)]
struct Recall {
    #[serde(default)]
    query: String,
    before_id: Option<usize>,
}

pub(crate) fn schemas() -> [Value; 2] {
    [
        json!({"type":"function","function":{
            "name":"remember", "description":format!("Save a shared note. Topic/note: {MAX_TOPIC}/{MAX_NOTE} UTF-8 bytes."),
            "parameters":{"type":"object", "properties":{
                "topic":{"type":"string","maxLength":MAX_TOPIC},
                "note":{"type":"string","maxLength":MAX_NOTE},
                "evidence":{"type":"array","maxItems":8,"items":{"type":"string"},"description":"Optional: tool name (latest result), call ID or delivered evidence ID."}
            },"required":["topic","note"],"additionalProperties":false}
        }}),
        json!({"type":"function","function":{
            "name":"recall", "description":"Read recent shared notes. Query matches all words in topic or note. Use before_id to continue.",
            "parameters":{"type":"object","properties":{"query":{"type":"string","maxLength":MAX_TOPIC},"before_id":{"type":"integer","minimum":1}},"additionalProperties":false}
        }}),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restored_memory_accepts_notes_through_4096() {
        let notes = (1..=128)
            .map(|id| json!({"author":"worker_1","topic":"fixture","note":id.to_string()}))
            .collect::<Vec<_>>();
        let memory: SharedMemory = serde_json::from_value(Value::Array(notes)).unwrap();
        let dialogue = Dialogue::start(String::new());
        let save = |id: usize| {
            let call = serde_json::from_value(json!({
                "id":"save","type":"function","function":{
                    "name":"remember",
                    "arguments":json!({"topic":"fixture","note":id.to_string()}).to_string()
                }
            }))
            .unwrap();
            memory.execute(&call, "worker_2", None, 1024, &dialogue)
        };
        for id in 129..=4096 {
            assert_eq!(save(id), format!("Saved shared memory {id}."));
        }
        assert_eq!(save(4097), "REFUSED: shared memory is full");
        assert_eq!(save(4096), "Already saved shared memory 4096.");
    }
}
