use std::collections::BTreeMap;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::*;

#[derive(Deserialize)]
struct Assignment {
    #[serde(deserialize_with = "assignment_field")]
    task: ratio_protocol::Task,
    #[serde(deserialize_with = "assignment_field")]
    paths: Vec<WritePath>,
}

// Some providers stringify nested tool arguments. Parse at most one extra
// layer, preserving duplicate-field checks and the original call.
fn unpack_json(raw: &RawValue) -> serde_json::Result<Cow<'_, str>> {
    if raw.get().starts_with('"') {
        Ok(Cow::Owned(serde_json::from_str(raw.get())?))
    } else {
        Ok(Cow::Borrowed(raw.get()))
    }
}

fn assignment_field<'de, D, T>(decoder: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let raw = <&RawValue>::deserialize(decoder)?;
    unpack_json(raw)
        .and_then(|json| serde_json::from_str(&json))
        .map_err(serde::de::Error::custom)
}

pub(super) struct PlanInput {
    pub(super) plan: String,
    pub(super) ownership: BTreeMap<String, Vec<WritePath>>,
    pub(super) tasks: Option<TaskGraph>,
}

// Keep this compatibility layer local to submit_plan. Decode at most one
// extra JSON layer, and leave the original tool call intact for the audit log.
pub(super) fn decode_plan(arguments: &str) -> Result<PlanInput> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct WirePlan<'a> {
        plan: String,
        #[serde(borrow)]
        ownership: &'a RawValue,
        #[serde(borrow)]
        tasks: Option<&'a RawValue>,
    }

    fn unpack<'a>(raw: &'a RawValue, prefix: char, hint: &str) -> Result<Cow<'a, str>> {
        let json = unpack_json(raw)?;
        ensure!(json.trim_start().starts_with(prefix), "{hint}");
        Ok(json)
    }

    let wire: WirePlan = serde_json::from_str(arguments)?;
    let ownership_hint = "ownership must be a JSON object mapping worker IDs to arrays of paths";
    let ownership = serde_json::from_str(&unpack(wire.ownership, '{', ownership_hint)?)
        .context(ownership_hint)?;
    let tasks = wire.tasks.map(|raw| -> Result<_> {
        let hint = "tasks must be a JSON array of objects with id, worker, description, depends_on and acceptance";
        let json = unpack(raw, '[', hint)?;
        match serde_json::from_str(&json) {
            Ok(tasks) => Ok(tasks),
            Err(error) => {
                if let Cow::Owned(text) = json
                    && let Some(tasks) = recover_description_quote(text, &error)
                {
                    return Ok(tasks);
                }
                Err(error).context(hint)
            }
        }
    }).transpose()?;
    Ok(PlanInput {
        plan: wire.plan,
        ownership,
        tasks,
    })
}

// Some providers lose one level of escaping inside a stringified task
// description. Only escape a premature closing quote followed by prose.
// Never rewrite identifiers, paths, dependencies or structural delimiters.
fn recover_description_quote(mut text: String, error: &serde_json::Error) -> Option<TaskGraph> {
    if !error.is_syntax() {
        return None;
    }
    let line_start: usize = text
        .split_inclusive('\n')
        .take(error.line().checked_sub(1)?)
        .map(str::len)
        .sum();
    let offset = line_start + error.column().checked_sub(1)?;
    let (before, after) = text.split_at_checked(offset)?;
    if !after.starts_with(char::is_alphabetic) || !before.ends_with(' ') {
        return None;
    }
    let prefix = before.trim_end_matches(' ');
    let (_, value) = prefix.rsplit_once("\"description\"")?;
    let value = value.trim_start().strip_prefix(':')?.trim_start();
    serde_json::from_str::<String>(value).ok()?;
    text.insert(prefix.len().checked_sub(1)?, '\\');
    serde_json::from_str(&text).ok()
}

impl Orchestrator<'_> {
    pub(super) async fn recover_plan(
        &self,
        session: &Session,
        workspace: &Path,
        workers: &[Worker],
        error: &str,
    ) -> Result<FrozenSubmission> {
        let schema = plan_schema(workers.len(), true);
        let parameters = &schema["function"]["parameters"]["properties"];
        let paths = parameters["ownership"]["properties"]["worker_1"].clone();
        // Future slots temporarily have no edges, so each contribution can be
        // checked for invalid references and cycles against the complete roster.
        let mut assignments = (1..=workers.len())
            .map(|index| {
                let id = format!("worker_{index}");
                ratio_protocol::Task {
                    id: id.clone(),
                    worker: id,
                    description: "Pending assignment".into(),
                    depends_on: Vec::new(),
                    acceptance: vec!["Pending assignment".into()],
                }
            })
            .collect::<Vec<_>>();
        let mut ownership = BTreeMap::new();
        let mut submission_call = None;
        for (index, worker) in workers.iter().enumerate() {
            let id = format!("worker_{}", index + 1);
            let mut task = parameters["tasks"]["items"].clone();
            task["properties"]["worker"]["enum"] = json!([id]);
            let schemas = [
                json!({"type":"function","function":{"name":"submit_worker_assignment","description":"Submit one worker assignment.","parameters":{
                "type":"object","properties":{"task":task,"paths":paths},"required":["task","paths"],"additionalProperties":false}}}),
            ];
            let system = Message::system(format!(
                "Recover a multi-worker plan one assignment at a time. Submit only {id} with submit_worker_assignment. Assign disjoint write paths. Use worker_N as each task ID and for predecessor IDs. Reference only the following workers: {}. No prose.",
                (1..=workers.len())
                    .map(|n| format!("worker_{n}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            let output = self.config.output_tokens;
            let input = self.config.context_window - output;
            let task = Message::user(format!(
                "Worker: {} / {}\nGoal: {}\nCoordination: {}\nExisting ownership: {}\nPrevious validation: {}",
                clip(&worker.name, 240),
                clip(&worker.persona, input / 2),
                clip(&session.goal, input / 2),
                clip(&session.dialogue.current_task(), input),
                clip(&serde_json::to_string(&ownership)?, input / 2),
                clip(error, 512)
            ));
            let mut correction = Message::user("Submit this assignment.");
            let mut repairs = 0u32;
            loop {
                self.api.wait_for_generation().await?;
                let messages = [&system, &task, &correction];
                ensure!(
                    estimate(&messages, &schemas) <= input,
                    "assignment recovery contract exceeds context budget"
                );
                let completed = match self
                    .api
                    .complete_as(
                        "lead_reviewer",
                        "Recover worker assignment",
                        self.config.reviewer_spec(),
                        &messages,
                        &schemas,
                        output,
                    )
                    .await
                {
                    Err(ApiError::Cancelled) => continue,
                    result => result?,
                };
                ensure!(
                    completed.finish_reason.as_deref() != Some("content_filter"),
                    "provider filtered assignment for {id}"
                );
                let parsed = (|| -> Result<_> {
                    ensure!(
                        !matches!(completed.finish_reason.as_deref(), Some("length")),
                        "return a complete concise assignment"
                    );
                    let Message::Assistant { tool_calls, .. } = completed.message else {
                        anyhow::bail!("expected assistant")
                    };
                    let [call] = tool_calls.as_slice() else {
                        anyhow::bail!("call submit_worker_assignment alone")
                    };
                    ensure!(
                        call.kind == "function"
                            && call.function.name == "submit_worker_assignment"
                            && !call.id.is_empty(),
                        "expected submit_worker_assignment"
                    );
                    let slot: Assignment = crate::api::tool_arguments(&call.function.arguments)?;
                    ensure!(
                        slot.task.id == id && slot.task.worker == id,
                        "assignment must use {id} as both task ID and owner"
                    );
                    let mut tasks = assignments.clone();
                    tasks[index] = slot.task.clone();
                    TaskGraph(tasks)
                        .dependencies(workers.len())
                        .map_err(anyhow::Error::msg)?;
                    let mut check = call.clone();
                    let mut paths = ownership.clone();
                    paths.insert(id.clone(), slot.paths.clone());
                    for remaining in index + 2..=workers.len() {
                        paths.insert(format!("worker_{remaining}"), Vec::new());
                    }
                    check.function.name = "submit_plan".into();
                    check.function.arguments =
                        json!({"plan":"Validate assignment ownership","ownership":paths})
                            .to_string();
                    parse_plan(&check, workers, workspace, false)?;
                    Ok((call.clone(), slot))
                })();
                match parsed {
                    Ok((call, slot)) => {
                        submission_call = Some(call);
                        ownership.insert(id.clone(), slot.paths);
                        assignments[index] = slot.task;
                        break;
                    }
                    Err(error) if !error.is::<std::io::Error>() => {
                        let reason = self.api.redact(&format!("{error:#}"));
                        correction = Message::user(format!(
                            "Correct {id}: {}. Submit task as an object and paths as an array, without stringifying either field.",
                            clip(&reason, 512)
                        ));
                        self.api.wait_for_assignment_retry(&id, repairs).await?;
                        repairs = repairs.saturating_add(1);
                    }
                    Err(error) => {
                        return Err(error).with_context(|| format!("recover assignment for {id}"));
                    }
                }
            }
        }
        let mut call = submission_call.context("no recovered assignments")?;
        let text = assignments
            .iter()
            .map(|task| {
                format!(
                    "{}: {}\nAcceptance: {}",
                    task.worker,
                    task.description,
                    task.acceptance.join(" | ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        call.function.name = "submit_plan".into();
        call.function.arguments =
            json!({"plan":text,"ownership":ownership,"tasks":assignments}).to_string();
        parse_plan(&call, workers, workspace, true).context("validate assembled recovery plan")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stringified_tasks_recover_one_lost_escape_in_description() {
        let tasks = r#"[
            {"id":"draft","worker":"worker_1","description":"Résumé: retain 'in general" hedging","acceptance":["reviewed"],"depends_on":[]}
        ]"#;
        let arguments =
            json!({"plan":"Review draft","tasks":tasks,"ownership":{"worker_1":[]}}).to_string();
        let input = decode_plan(&arguments).unwrap();
        let graph = input.tasks.unwrap();
        assert_eq!(
            graph.0[0].description,
            r#"Résumé: retain 'in general" hedging"#
        );
        assert!(graph.dependencies(1).is_ok());
    }

    #[test]
    fn plan_decoding_leaves_malformed_structure_for_model_repair() {
        let mut arguments = json!({"plan":"Review draft","ownership":{"worker_1":[]}});
        for invalid in [
            r#"[{"id":"draft","worker":"worker_1","acceptance":["reviewed"],"depends_on":[]}]"#,
            r#"[{"id":"draft","worker":"worker_1","description":"draft","acceptance":["bad" quote"],"depends_on":[]}]"#,
            r#"[{"description":"first","description":"second","id":"draft","worker":"worker_1","acceptance":["reviewed"],"depends_on":[]}]"#,
            r#""[]""#,
        ] {
            arguments["tasks"] = json!(invalid);
            let error = decode_plan(&arguments.to_string()).err().unwrap();
            assert!(error.to_string().contains("tasks must be a JSON array"));
        }
        let invalid = json!({"plan":"Review draft","ownership":r#"{"worker_1":[{"path":"bad" path","directory":false}]}"#});
        assert!(decode_plan(&invalid.to_string()).is_err());
    }
}
