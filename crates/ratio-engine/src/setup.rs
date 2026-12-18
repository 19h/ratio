mod campaign;

pub use campaign::{Campaign, Check, Execution};

use std::collections::{BTreeMap, HashMap, HashSet, btree_map::Entry};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    api::{Api, ApiError, Message},
    config::{Config, Stakeholder, Worker},
    context::estimate,
    session::Session,
};

pub(crate) const ACTOR: &str = "setup_agent";
pub(crate) const LABEL: &str = "Setup agent";

pub(crate) enum Audit<'a> {
    Brief(&'a str),
    Attempt {
        message: &'a Message,
        state: &'static str,
        result: &'a str,
    },
    Failure(&'a str),
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Draft {
    pub goal: String,
    pub stakeholders: Vec<Stakeholder>,
    #[serde(default)]
    pub reviewers: Vec<Stakeholder>,
    #[serde(default)]
    pub workers: Vec<Worker>,
    #[serde(default)]
    pub acceptance: Vec<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign: Option<Campaign>,
    #[serde(skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub execution: Option<Execution>,
}

impl Draft {
    pub fn seed(config: &Config) -> Self {
        Self {
            goal: config.goal.clone().unwrap_or_default(),
            stakeholders: config.stakeholders.clone(),
            reviewers: config.reviewers.clone(),
            workers: config.workers.clone(),
            acceptance: Vec::new(),
            message: String::new(),
            campaign: None,
            execution: None,
        }
    }

    pub fn into_session(self) -> Session {
        let mut session = Session::new(self.goal.clone());
        self.apply(&mut session);
        session
    }

    pub(crate) fn apply(self, session: &mut Session) {
        session.goal = self.goal;
        if let Some(warning) = self
            .execution
            .as_ref()
            .and_then(|execution| execution.pending_ownership.as_deref())
        {
            session.dialogue.task.push_str("\n\n");
            session.dialogue.task.push_str(warning);
        }
        if let Some(campaign) = &self.campaign {
            session.dialogue.task.push_str(&format!(
                "\nDraft campaign for coordination:\n{}",
                serde_json::to_string(campaign).expect("serializable campaign")
            ));
        }
        session.campaign_execution = self.execution;
        session.stakeholders = Some(self.stakeholders);
        session.reviewers = Some(self.reviewers);
        session.require_task_graph |= !self.acceptance.is_empty() && !self.workers.is_empty();
        if !self.acceptance.is_empty() {
            session.dialogue.task.push_str(&format!(
                "\nStartup acceptance criteria:\n{}",
                self.acceptance.join("\n")
            ));
        }
        session.workers = Some(self.workers);
        session.team_acceptance = self.acceptance;
    }
}

pub async fn refine(config: &Config, api: &Api, draft: &Draft, user: &str) -> Result<Draft> {
    refine_audited(config, api, draft, user, |_| Ok(())).await
}

pub(crate) async fn refine_audited(
    config: &Config,
    api: &Api,
    draft: &Draft,
    user: &str,
    mut audit: impl FnMut(Audit<'_>) -> Result<()>,
) -> Result<Draft> {
    let generate = !config.fixed_team && config.workers.is_empty();
    let facts = if generate {
        let workspace = config.cwd.clone();
        let discover_checks = config.orchestration.verification_commands.is_none();
        let detect_staging = config.orchestration.stage_workspace.is_none();
        Some(
            tokio::task::spawn_blocking(move || {
                campaign::WorkspaceFacts::read(&workspace, discover_checks, detect_staging)
            })
            .await?,
        )
    } else {
        None
    };
    let capabilities = facts.as_ref().map(|facts| json!({
        "check_catalog": facts.checks,
        "configured_checks": config.orchestration.verification_commands,
        "staging_override": config.orchestration.stage_workspace,
        "git_root_with_head": facts.git_root_with_head,
        "max_parallel_agents": config.orchestration.max_parallel_agents,
        "inspection_shell": config.orchestration.allow_inspection_shell,
        "mcp_servers": config.mcp_servers.iter().map(|(name, server)| json!({
            "name": name, "inspection_tools": server.inspection_tools,
            "work_tools": server.tools, "allow_all": server.allow_all, "deny_tools": server.deny_tools,
        })).collect::<Vec<_>>(),
    }));
    let worker_prompt = if generate {
        format!(
            "Include 1 to 64 workers with name and persona, project acceptance criteria, and a campaign object with draft tasks, ownership, rationale, and supported settings. Roster size and concurrent slot count are separate. Use worker_1 through worker_N in roster order or exact roster names for task owners and ownership keys. Include each worker's ownership once.\nWorkspace capabilities: {}",
            capabilities.as_ref().expect("generation capabilities")
        )
    } else {
        "Retain the configured workers. Include project acceptance criteria in an acceptance array."
            .into()
    };
    let instructions = Message::system(format!(
        "{}\nPreserve configured reviewers and stakeholders. Names must be unique across both lists, ignoring case and surrounding whitespace.\n\
         Include goal, reviewers, stakeholders, and message. goal and message are strings. reviewers and stakeholders are arrays, which may be empty, of objects with name, persona (the participant description), phases (an array of planning and/or review), and optional agent with a model string. Return the full current proposal after each refinement. Put your response or question in message.\n\
         {worker_prompt}\n{}\nWorkspace: {}\nConfigured constraints:\n{}{}",
        campaign::ARCHITECT,
        if generate {
            "Return the proposal by calling submit_team alone."
        } else {
            "Return the proposal as JSON text."
        },
        config.cwd.display(),
        config.constraints.prompt(),
        config
            .project_instructions()
            .map(|text| crate::instructions::prompt(&text))
            .unwrap_or_default()
    ));
    let mut previous = draft.clone();
    let mut length_retries = 0;
    let mut correction = None;
    let schemas = facts
        .as_ref()
        .map_or_else(Vec::new, |facts| vec![team_schema(&facts.checks)]);
    let model = config.reviewer_spec();
    let contract = if generate { "submit_team" } else { "JSON text" };
    audit(Audit::Brief(&format!(
        "Ratio Campaign Architect\nModel: {}\nResponse contract: {contract}\nWorkspace: {}\nRequest: {}\nTask: {user}\n{worker_prompt}",
        model.model,
        config.cwd.display(),
        draft.goal,
    )))?;
    loop {
        let prompt = Message::user(format!(
            "Current proposal (JSON):\n{}\n\nUser input:\n{user}{}",
            serde_json::to_string(&previous)?,
            if length_retries > 0 {
                "\nUse concise descriptions and return complete JSON."
            } else {
                ""
            }
        ));
        let mut messages = vec![&instructions, &prompt];
        if let Some(message) = &correction {
            messages.push(message);
        }
        ensure!(
            estimate(&messages, &schemas).saturating_add(config.output_tokens)
                <= config.context_window,
            "setup proposal and feedback exceed the context budget"
        );
        api.wait_for_generation().await?;
        let completion = match api
            .complete_as(
                ACTOR,
                LABEL,
                config.reviewer_spec(),
                &messages,
                &schemas,
                config.output_tokens,
            )
            .await
        {
            Err(ApiError::Cancelled) => continue,
            Ok(completion) => completion,
            Err(error) => {
                audit(Audit::Failure(&error.to_string()))?;
                return Err(error.into());
            }
        };
        match completion.finish_reason.as_deref() {
            Some("length") if length_retries < 2 => {
                audit(Audit::Attempt {
                    message: &completion.message,
                    state: "failed",
                    result: "Provider truncated the proposal. Retrying with a shorter prompt.",
                })?;
                length_retries += 1;
                previous.message =
                    crate::context::clip(&previous.message, previous.message.len() / 3);
                continue;
            }
            Some(finish @ ("length" | "content_filter")) => {
                let reason = if finish == "length" {
                    let fixed_team = if generate {
                        ", or use --fixed-team to skip team generation for a run"
                    } else {
                        ""
                    };
                    format!(
                        "provider stopped before returning the full proposal (finish_reason length, output cap {} tokens). Raise output_tokens or shorten the request{fixed_team}",
                        config.output_tokens,
                    )
                } else {
                    "provider stopped before returning the full proposal (finish_reason content_filter). The provider filtered the response".to_owned()
                };
                audit(Audit::Attempt {
                    message: &completion.message,
                    state: "failed",
                    result: &reason,
                })?;
                anyhow::bail!("{reason}");
            }
            _ => {}
        }
        match decode(&completion.message, generate).and_then(|mut draft| {
            let mut manual_checks = Vec::new();
            if let Some(facts) = &facts {
                let configured_names: HashSet<_> = config
                    .reviewers
                    .iter()
                    .chain(&config.stakeholders)
                    .map(|agent| agent.name.trim().to_lowercase())
                    .collect();
                for (agents, configured) in [
                    (&mut draft.reviewers, &config.reviewers),
                    (&mut draft.stakeholders, &config.stakeholders),
                ] {
                    agents.retain(|agent| !configured_names.contains(&agent.name.to_lowercase()));
                    agents.splice(0..0, configured.iter().cloned());
                }
                ensure!(
                    draft.reviewers.len() + draft.stakeholders.len() <= 64,
                    "proposal plus configured participants exceeds the 64-person panel limit"
                );
                ensure!(
                    (1..=64).contains(&draft.workers.len()),
                    "return a worker roster within the requested count"
                );
                ensure!(
                    !draft.acceptance.is_empty()
                        && draft
                            .acceptance
                            .iter()
                            .all(|criterion| !criterion.trim().is_empty()),
                    "include project acceptance criteria"
                );
                let mut names = HashSet::new();
                for worker in &mut draft.workers {
                    worker.name = worker.name.trim().to_owned();
                    worker.persona = worker.persona.trim().to_owned();
                    worker.model = None;
                    worker.reasoning_effort = None;
                    ensure!(
                        !worker.name.is_empty()
                            && !worker.persona.is_empty()
                            && names.insert(worker.name.to_lowercase()),
                        "each worker needs a unique name and assignment"
                    );
                }
                if let Some(campaign) = &mut draft.campaign {
                    canonicalize_owners(campaign, &draft.workers)?;
                    campaign.verification_checks.retain(|id| {
                        if facts.checks.iter().any(|check| &check.id == id) {
                            return true;
                        }
                        if !id.trim().is_empty() && !manual_checks.contains(id) {
                            manual_checks.push(id.clone());
                        }
                        false
                    });
                }
                for check in &manual_checks {
                    let criterion = format!("Manual verification requirement from setup: {check}");
                    if !draft.acceptance.contains(check) && !draft.acceptance.contains(&criterion) {
                        draft.acceptance.push(criterion);
                    }
                }
                draft.execution =
                    Some(facts.resolve(config, draft.campaign.as_ref(), &draft.workers)?);
            } else {
                draft.campaign = None;
                draft.workers.clone_from(&config.workers);
            }
            Ok((draft, manual_checks))
        }) {
            Ok((draft, manual_checks)) => {
                let result = if manual_checks.is_empty() {
                    "Proposal accepted.".to_owned()
                } else {
                    format!(
                        "Proposal accepted. Check selections outside the catalog were retained as manual acceptance requirements: {}",
                        serde_json::to_string(&manual_checks)?
                    )
                };
                audit(Audit::Attempt {
                    message: &completion.message,
                    state: "completed",
                    result: &result,
                })?;
                return Ok(draft);
            }
            Err(error) => {
                let reason = format!("{error:#}");
                audit(Audit::Attempt {
                    message: &completion.message,
                    state: "refused",
                    result: &reason,
                })?;
                // Keep only the latest refusal. Large rejected drafts must not
                // crowd the original request out of the context window.
                let feedback = format!(
                    "Correct the proposal and resubmit the complete {contract} response. Validation error: {}",
                    crate::context::clip(&reason, 2048)
                );
                let mut next = Message::user(feedback.clone());
                if let Message::Assistant {
                    content,
                    tool_calls,
                    ..
                } = &completion.message
                {
                    let rejected = match tool_calls.as_slice() {
                        [call] => Some(call.function.arguments.as_str()),
                        [] => content.as_deref(),
                        _ => None,
                    };
                    if let Some(rejected) = rejected {
                        let with_draft = Message::user(format!(
                            "{feedback}\nRejected proposal for revision:\n{rejected}"
                        ));
                        if estimate(&[&instructions, &prompt, &with_draft], &schemas)
                            <= config.context_window - config.output_tokens
                        {
                            next = with_draft;
                        }
                    }
                }
                correction = Some(next);
            }
        }
    }
}

fn canonicalize_owners(campaign: &mut Campaign, workers: &[Worker]) -> Result<()> {
    let mut aliases = HashMap::new();
    for index in 1..=workers.len() {
        let id = format!("worker_{index}");
        aliases.insert(id.clone(), id);
    }
    for (index, worker) in workers.iter().enumerate() {
        let name = worker.name.to_lowercase();
        let id = format!("worker_{}", index + 1);
        ensure!(
            aliases.get(&name).is_none_or(|owner| owner == &id),
            "worker name {:?} conflicts with another worker's positional ID",
            worker.name
        );
        aliases.insert(name, id);
    }
    let resolve = |owner: &str| {
        aliases
            .get(&owner.trim().to_lowercase())
            .cloned()
            .unwrap_or_else(|| owner.to_owned())
    };
    let mut ownership = BTreeMap::new();
    for (owner, paths) in std::mem::take(&mut campaign.ownership) {
        match ownership.entry(resolve(&owner)) {
            Entry::Vacant(entry) => {
                entry.insert(paths);
            }
            Entry::Occupied(entry) => anyhow::bail!(
                "duplicate ownership entries for {} after resolving roster names",
                entry.key()
            ),
        }
    }
    campaign.ownership = ownership;
    for task in &mut campaign.tasks.0 {
        task.worker = resolve(&task.worker);
    }
    Ok(())
}

fn team_schema(checks: &[Check]) -> Value {
    let ids: Vec<_> = checks.iter().map(|check| &check.id).collect();
    let verification = if ids.is_empty() {
        json!({"type":"array","maxItems":0,"items":{"type":"string"},
            "description":"No automatic checks are available. Put manual requirements in acceptance."})
    } else {
        json!({"type":"array","uniqueItems":true,"items":{"type":"string","enum":ids},
            "description":"Use exact check IDs. Put other verification requirements in acceptance."})
    };
    let participant = json!({"type":"object","properties":{
        "name":{"type":"string"},"persona":{"type":"string"},"phases":{"type":"array","minItems":1,
        "items":{"type":"string","enum":["planning","review"]}}},"required":["name","persona","phases"]});
    json!({"type":"function","function":{"name":"submit_team","description":"Submit the complete startup roster and acceptance criteria as the sole call.","parameters":{
        "type":"object","properties":{
        "goal":{"type":"string"},"message":{"type":"string"},
        "stakeholders":{"type":"array","items":participant},
        "reviewers":{"type":"array","items":participant},
        "workers":{"type":"array","minItems":1,"maxItems":64,"items":{"type":"object","properties":{"name":{"type":"string"},"persona":{"type":"string"}},"required":["name","persona"]}},
        "acceptance":{"type":"array","minItems":1,"items":{"type":"string"}},
        "campaign":{"type":"object","additionalProperties":false,"properties":{
            "tasks":{"type":"array","maxItems":64,"items":{"type":"object","additionalProperties":false,
                "properties":{"id":{"type":"string"},"worker":{"type":"string","description":"Position ID worker_1 through worker_N in roster order, or the exact roster name."},"description":{"type":"string"},
                    "depends_on":{"type":"array","items":{"type":"string"}},
                    "acceptance":{"type":"array","items":{"type":"string"}}},
                "required":["id","worker","description","depends_on","acceptance"]}},
            "ownership":{"type":"object","description":"Map each worker's position ID or exact roster name to one array of {path, directory} entries.",
                "additionalProperties":{"type":"array","items":{"type":"object","additionalProperties":false,
                    "properties":{"path":{"type":"string"},"directory":{"type":"boolean"}},"required":["path","directory"]}}},
            "rationale":{"type":"string"},
            "verification_checks":verification,
            "prefer_staging":{"type":"boolean"},
            "max_parallel_agents":{"type":"integer","minimum":1}
        },"required":["tasks","ownership","rationale"]}},
        "required":["goal","message","stakeholders","reviewers","workers","acceptance"]}}})
}

fn decode(message: &Message, typed: bool) -> Result<Draft> {
    let Message::Assistant {
        content,
        tool_calls,
        ..
    } = message
    else {
        anyhow::bail!("setup model did not return proposal text");
    };
    let mut encoded: serde_json::Value = if typed {
        let [call] = tool_calls.as_slice() else {
            anyhow::bail!("call submit_team alone")
        };
        ensure!(
            call.kind == "function" && call.function.name == "submit_team" && !call.id.is_empty(),
            "expected submit_team"
        );
        crate::api::tool_arguments(&call.function.arguments)?
    } else {
        ensure!(
            tool_calls.is_empty(),
            "setup model returned unexpected tool calls"
        );
        serde_json::from_str(unfence(
            content.as_deref().context("missing setup proposal text")?,
        ))
        .context("decode setup proposal JSON")?
    };
    ensure!(
        !encoded["campaign"].is_string(),
        "campaign must be a JSON object. Remove the surrounding quotes and unescape the nested JSON."
    );
    for field in ["stakeholders", "reviewers"] {
        if let Some(list) = encoded
            .get_mut(field)
            .and_then(serde_json::Value::as_array_mut)
        {
            for entry in list {
                if let Some(entry) = entry.as_object_mut() {
                    entry.retain(|key, _| {
                        matches!(
                            key.as_str(),
                            "name" | "description" | "persona" | "phases" | "agent"
                        )
                    });
                }
            }
        }
    }
    let mut draft: Draft =
        serde_json::from_value(encoded).context("validate setup proposal fields")?;
    draft.goal = draft.goal.trim().to_owned();
    ensure!(!draft.goal.is_empty(), "setup model returned an empty goal");
    let mut names = HashSet::new();
    ensure!(
        draft.reviewers.len() + draft.stakeholders.len() <= 64,
        "configure at most 64 reviewers and stakeholders combined"
    );
    for stakeholder in draft.reviewers.iter_mut().chain(&mut draft.stakeholders) {
        stakeholder.name = stakeholder.name.trim().to_owned();
        stakeholder.persona = stakeholder.persona.trim().to_owned();
        ensure!(
            !stakeholder.name.is_empty()
                && !stakeholder.persona.is_empty()
                && !stakeholder.phases.is_empty(),
            "each stakeholder needs a name, description, and at least one phase"
        );
        ensure!(
            names.insert(stakeholder.name.to_lowercase()),
            "Duplicate name {:?}. Names must be unique across reviewers and stakeholders, ignoring case and surrounding whitespace. Rename one entry or merge duplicate roles.",
            stakeholder.name
        );
    }
    Ok(draft)
}

fn unfence(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .and_then(|text| text.strip_suffix("```"))
        .map_or(text, str::trim)
}
