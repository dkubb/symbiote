//! Read the task graph shared by the plan order and port budget checks.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use yaml_rust2::{Yaml, YamlLoader};

use crate::domain::TaskId;

/// Tasks in file order with unique IDs, whose prerequisites are all among them.
#[derive(Debug)]
pub(super) struct PlanTasks(Vec<PlanTask>);

impl PlanTasks {
    pub(super) fn as_slice(&self) -> &[PlanTask] {
        &self.0
    }
}

#[derive(Debug)]
pub(super) struct PlanTask {
    pub(super) id: TaskId,
    pub(super) depends_on: Vec<TaskId>,
}

pub(super) fn read_plan_tasks(path: &Path) -> Result<PlanTasks, String> {
    let content = fs::read_to_string(path)
        .map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
    parse_plan_tasks(path, &content)
}

pub(super) fn parse_plan_tasks(path: &Path, content: &str) -> Result<PlanTasks, String> {
    let source = path.display();
    let docs = YamlLoader::load_from_str(content)
        .map_err(|err| format!("failed to parse YAML in `{source}`: {err}"))?;
    let [doc] = docs.as_slice() else {
        return Err(format!(
            "`{source}`: expected exactly one YAML document, found {}",
            docs.len()
        ));
    };
    let Some(root) = doc.as_hash() else {
        return Err(format!("`{source}`: expected top-level YAML mapping"));
    };
    if root.contains_key(&Yaml::String("baseline".to_owned())) {
        return Err(format!("`{source}`: top-level `baseline` is not supported"));
    }
    let Some(tasks) = doc["tasks"].as_vec() else {
        return Err(format!("`{source}`: missing `tasks:` sequence"));
    };

    let id_key = Yaml::String("id".to_owned());
    let depends_on_key = Yaml::String("depends_on".to_owned());
    let gates_key = Yaml::String("baseline_gates".to_owned());
    let mut ids = BTreeSet::new();
    let mut parsed = Vec::with_capacity(tasks.len());
    for (index, task) in tasks.iter().enumerate() {
        let Some(task) = task.as_hash() else {
            return Err(format!("`{source}`: task entry #{index} is not a YAML mapping"));
        };
        let Some(raw_id) = task.get(&id_key) else {
            return Err(format!("`{source}`: task entry #{index} is missing `id`"));
        };
        let Some(raw_id) = raw_id.as_str() else {
            return Err(format!("`{source}`: task entry #{index} has non-string `id`"));
        };
        let id = parse_id(raw_id).map_err(|err| {
            format!("`{source}`: task entry #{index} has invalid `id` `{raw_id}`: {err}")
        })?;
        // dag-chart puts this name first in `depends_on`, even without a baseline.
        if id.as_str() == "main" {
            return Err(format!("`{source}`: task entry #{index} has the reserved `id` `main`"));
        }
        if !ids.insert(id.clone()) {
            return Err(format!("`{source}`: task entry #{index} has duplicate task `id` `{id}`"));
        }
        if task.contains_key(&gates_key) {
            return Err(format!("`{source}`: task `{id}` has unsupported `baseline_gates`"));
        }
        let depends_on = parse_depends_on(task.get(&depends_on_key), &id)
            .map_err(|err| format!("`{source}`: task `{id}` {err}"))?;
        parsed.push(PlanTask { id, depends_on });
    }

    for task in &parsed {
        for dependency in &task.depends_on {
            if !ids.contains(dependency) {
                return Err(format!(
                    "`{source}`: task `{}` has unknown `depends_on` entry `{dependency}`",
                    task.id
                ));
            }
        }
    }
    Ok(PlanTasks(parsed))
}

fn parse_id(raw: &str) -> Result<TaskId, String> {
    let id = raw.parse::<TaskId>().map_err(|err| err.to_string())?;
    // References in the plan use the IDs' original spelling.
    if id.as_str() != raw {
        return Err("expected an ID without surrounding whitespace".to_owned());
    }
    Ok(id)
}

fn parse_depends_on(value: Option<&Yaml>, id: &TaskId) -> Result<Vec<TaskId>, String> {
    let dependencies = match value {
        None => return Ok(Vec::new()),
        Some(Yaml::Array(dependencies)) => dependencies,
        Some(_) => return Err("has a `depends_on` value that is not a list".to_owned()),
    };
    let mut seen = BTreeSet::new();
    let mut parsed = Vec::with_capacity(dependencies.len());
    for (index, entry) in dependencies.iter().enumerate() {
        let Some(raw) = entry.as_str() else {
            return Err(format!("has non-string `depends_on` entry #{index}"));
        };
        let dependency = parse_id(raw)
            .map_err(|err| format!("has invalid `depends_on` entry #{index} `{raw}`: {err}"))?;
        if dependency == *id {
            return Err("depends on itself".to_owned());
        }
        if !seen.insert(dependency.clone()) {
            return Err(format!("has duplicate `depends_on` entry `{dependency}`"));
        }
        parsed.push(dependency);
    }
    Ok(parsed)
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/plan_tasks.rs"]
mod proptests;
