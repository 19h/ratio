// Reconstruct and freeze the submit_plan payload that the lead reviewer of a
// campaign failed to submit (protocol error at the FreezePlan stage), moving
// the session to the Acknowledge phase exactly as a successful freeze would.
//
// Usage:
//   cargo run -p ratio-engine --example patch_campaign_plan -- \
//       [patch_input.json] [workspace_dir] [--dry-run]
//
// patch_input.json is `{ "plan": String, "ownership": BTreeMap<String, Vec<WritePath>>,
// "tasks": Vec<Task> }`. The script refuses to run unless the latest run in the
// workspace is still at FreezePlan with no frozen plan.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use ratio_engine::context::Dialogue;
use ratio_engine::session::{Phase, Session, Store, WorkerPlan, WritePath};
use ratio_protocol::{Task, TaskGraph};
use serde::Deserialize;

#[derive(Deserialize)]
struct PatchInput {
    plan: String,
    ownership: BTreeMap<String, Vec<WritePath>>,
    tasks: Vec<Task>,
}

/// Mirrors the path rules of parse_plan_fields / ownership_conflict in the
/// orchestrator (crates/ratio-engine/src/orchestrator.rs).
fn check_paths(ownership: &[Vec<WritePath>]) -> Result<()> {
    for (index, paths) in ownership.iter().enumerate() {
        for entry in paths {
            let path = Path::new(&entry.path);
            ensure!(
                path.as_os_str() != "",
                "worker_{} claims an empty path",
                index + 1
            );
            for component in path.components() {
                if component == std::path::Component::CurDir {
                    continue;
                }
                let Some(name) = component.as_os_str().to_str() else {
                    bail!("invalid write path {:?}", entry.path);
                };
                ensure!(
                    name != ".git" && name != ".ratio",
                    "invalid write path {:?}",
                    entry.path
                );
            }
        }
        for other in ownership.iter().take(index) {
            for entry in paths {
                for candidate in other {
                    let overlaps = |a: &WritePath, b: &WritePath| {
                        a.path == b.path || (a.directory && b.path.starts_with(&a.path))
                    };
                    ensure!(
                        !(overlaps(entry, candidate) || overlaps(candidate, entry)),
                        "overlapping worker write paths: worker_{} claims {:?} and an earlier worker claims {:?}",
                        index + 1,
                        entry.path,
                        candidate.path
                    );
                }
            }
        }
    }
    Ok(())
}

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let input_path = args
        .next()
        .unwrap_or_else(|| "/tmp/ratio_patch/patch_input.json".to_owned());
    let workspace = args
        .next()
        .unwrap_or_else(|| "/Users/int/dev/ratio/py".to_owned());
    let dry_run = args.next().as_deref() == Some("--dry-run");

    let input: PatchInput = serde_json::from_reader(std::fs::File::open(&input_path)?)
        .with_context(|| format!("read {input_path}"))?;

    let store = Store::open(Path::new(&workspace))?;
    let mut session: Session = store.load_run(None)?;
    println!(
        "loaded run {} (phase {:?})",
        session.run_id(),
        session.phase
    );
    ensure!(
        session.phase == Phase::FreezePlan,
        "expected the latest run to be at FreezePlan"
    );
    ensure!(
        session.worker_plan.is_none(),
        "a plan is already frozen for this run"
    );
    let workers = session
        .workers
        .clone()
        .context("session has no worker roster")?;
    ensure!(!workers.is_empty(), "worker roster is empty");
    ensure!(
        input.tasks.len() == workers.len(),
        "expected {} tasks, got {}",
        workers.len(),
        input.tasks.len()
    );
    ensure!(
        !input.plan.trim().is_empty(),
        "submit_plan requires nonempty plan text"
    );

    // One ownership entry per worker, in roster order.
    let mut ownership: Vec<Vec<WritePath>> = Vec::with_capacity(workers.len());
    for index in 1..=workers.len() {
        let id = format!("worker_{index}");
        let paths = input
            .ownership
            .get(&id)
            .with_context(|| format!("missing ownership for {id}"))?;
        ownership.push(paths.clone());
    }
    check_paths(&ownership)?;

    let graph = TaskGraph(input.tasks);
    graph
        .dependencies(workers.len())
        .map_err(anyhow::Error::msg)
        .context("validate task graph")?;

    let cycle = session.cycle;
    let attempt = session.plan_attempt;
    let plan = WorkerPlan::freeze(input.plan, cycle, attempt, &workers, ownership)
        .bind_graph(Some(graph), cycle, &workers);

    // The invariants the Acknowledge phase checks on a frozen plan.
    assert_eq!(plan.attempt, session.plan_attempt);
    assert_eq!(plan.id, plan.digest(cycle, &workers));
    println!("frozen plan id: {}", plan.id);

    session.phase = Phase::Acknowledge;
    session.worker_plan = Some(plan);
    session.dialogue = Dialogue::start(String::new());
    session.worker_progress.clear();

    // Clear `stopped` (pub(crate)) and `phase_result` (pub(crate)) through a
    // JSON round trip so the checkpoint matches a natural post-freeze state.
    let mut value = serde_json::to_value(&session)?;
    value["stopped"] = serde_json::Value::Null;
    value["phase_result"] = serde_json::Value::Null;
    let session: Session = serde_json::from_value(value)?;
    if dry_run {
        println!("dry run: not saving");
        return Ok(());
    }
    store.save(&session)?;

    // Re-read from the journal and verify the Acknowledge invariants hold.
    let verify: Session = store.load_run(None)?;
    let plan = verify
        .worker_plan
        .as_ref()
        .context("plan missing after reload")?;
    let roster = verify.workers.as_deref().context("reload roster")?;
    assert_eq!(verify.phase, Phase::Acknowledge);
    assert_eq!(plan.attempt, verify.plan_attempt);
    assert_eq!(plan.id, plan.digest(verify.cycle, roster));
    plan.graph
        .as_ref()
        .context("plan graph missing after reload")?
        .dependencies(roster.len())
        .map_err(anyhow::Error::msg)
        .context("reload graph")?;
    println!(
        "patched run {}: phase {:?}, frozen plan {}",
        verify.run_id(),
        verify.phase,
        plan.id
    );
    Ok(())
}
