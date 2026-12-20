// recipes.rs — reusable compositions of the existing AI writing workflow
// (AW-B09, DEC-0063).
//
// A recipe is data, not a second prompt builder. Its steps name the existing
// critique roles, transformation contracts, protected passages and report
// surfaces. The editor executes those steps through the shared request and
// proposal paths. Only a transformation waits for document approval; read-only
// critique and report steps never write the source.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::contracts::{self, Contract, ContractReport, RuleResult, RuleStatus};
use crate::critique::CritiqueRole;
use crate::i18n;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipeStepKind {
    Critique,
    Structure,
    Transform,
    ProtectedSpans,
    DiffReport,
}

/// One persisted recipe step. References use stable ids rather than picker
/// indices or localized labels. `passages` contains literal protected text;
/// character ranges are captured from the editor at run time instead of being
/// persisted as stale document coordinates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeStep {
    pub id: String,
    pub kind: RecipeStepKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_id: Option<String>,
    #[serde(default)]
    pub instruction: String,
    /// Optional stable model id for this workflow step. `None` inherits the
    /// resolved recipe/global model; no credentials are persisted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub passages: Vec<String>,
}

impl RecipeStep {
    pub fn new(id: &str, kind: RecipeStepKind) -> Self {
        Self {
            id: id.to_string(),
            kind,
            role: None,
            contract_id: None,
            instruction: String::new(),
            model: None,
            passages: Vec::new(),
        }
    }

    pub fn critique(id: &str, role: CritiqueRole) -> Self {
        let mut step = Self::new(id, RecipeStepKind::Critique);
        step.role = Some(role.id().to_string());
        step
    }

    pub fn structure(id: &str) -> Self {
        let mut step = Self::new(id, RecipeStepKind::Structure);
        step.role = Some(CritiqueRole::StructuralEditor.id().to_string());
        step
    }

    pub fn transform(id: &str, contract_id: &str, instruction: &str) -> Self {
        let mut step = Self::new(id, RecipeStepKind::Transform);
        step.contract_id = Some(contract_id.to_string());
        step.instruction = instruction.to_string();
        step
    }

    pub fn protected_spans(id: &str) -> Self {
        Self::new(id, RecipeStepKind::ProtectedSpans)
    }

    pub fn diff_report(id: &str) -> Self {
        Self::new(id, RecipeStepKind::DiffReport)
    }

    pub fn role(&self) -> Result<CritiqueRole, String> {
        let id = self
            .role
            .as_deref()
            .ok_or_else(|| format!("Recipe step {} has no critique role", self.id))?;
        CritiqueRole::ALL
            .into_iter()
            .find(|role| role.id() == id)
            .ok_or_else(|| format!("Recipe step {} has an unknown critique role", self.id))
    }

    pub fn contract(&self) -> Result<Contract, String> {
        let id = self
            .contract_id
            .as_deref()
            .ok_or_else(|| format!("Recipe step {} has no transformation contract", self.id))?;
        contracts::contract_choices()
            .into_iter()
            .find(|contract| contract.id == id)
            .ok_or_else(|| {
                format!(
                    "Recipe step {} has an unknown transformation contract",
                    self.id
                )
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    pub id: String,
    pub name: String,
    pub description: String,
    pub steps: Vec<RecipeStep>,
}

impl Recipe {
    pub fn validate(&self) -> Result<(), String> {
        if self.id.trim().is_empty() {
            return Err("A recipe needs a stable id".to_string());
        }
        if self.name.trim().is_empty() {
            return Err(format!("Recipe {} has an empty name", self.id));
        }
        if self.steps.is_empty() {
            return Err(format!("Recipe {} has no steps", self.id));
        }
        let mut step_ids = BTreeSet::new();
        for step in &self.steps {
            if step.id.trim().is_empty() {
                return Err(format!("Recipe {} has a step without an id", self.id));
            }
            if !step_ids.insert(step.id.as_str()) {
                return Err(format!("Recipe {} repeats step id {}", self.id, step.id));
            }
            if step
                .model
                .as_deref()
                .is_some_and(|model| model.trim().is_empty())
            {
                return Err(format!(
                    "Recipe step {} has an empty model override",
                    step.id
                ));
            }
            if step
                .model
                .as_deref()
                .is_some_and(|model| model != model.trim())
            {
                return Err(format!(
                    "Recipe step {} has a model override with surrounding whitespace",
                    step.id
                ));
            }
            if step
                .contract_id
                .as_deref()
                .is_some_and(|id| id.starts_with("compress-"))
            {
                return Err(format!(
                    "Recipe step {} cannot use parameterized compression; use a static contract",
                    step.id
                ));
            }
            match step.kind {
                RecipeStepKind::Critique | RecipeStepKind::Structure => {
                    step.role()?;
                }
                RecipeStepKind::Transform => {
                    step.contract()?;
                    if step.instruction.trim().is_empty() {
                        return Err(format!(
                            "Recipe step {} needs a transformation instruction",
                            step.id
                        ));
                    }
                }
                RecipeStepKind::ProtectedSpans => {
                    let mut passages = BTreeSet::new();
                    for passage in &step.passages {
                        if passage.is_empty() {
                            return Err(format!(
                                "Recipe step {} contains an empty protected passage",
                                step.id
                            ));
                        }
                        if !passages.insert(passage) {
                            return Err(format!(
                                "Recipe step {} repeats a protected passage",
                                step.id
                            ));
                        }
                    }
                }
                RecipeStepKind::DiffReport => {}
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct RecipeLibrary {
    pub recipes: Vec<Recipe>,
}

impl RecipeLibrary {
    pub fn validate(&self) -> Result<(), String> {
        let mut ids = BTreeSet::new();
        for recipe in &self.recipes {
            if !ids.insert(recipe.id.as_str()) {
                return Err(format!("The recipe library repeats id {}", recipe.id));
            }
            recipe.validate()?;
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&Recipe> {
        self.recipes.iter().find(|recipe| recipe.id == id)
    }
}

/// The shipped examples are stable, reusable compositions rather than a new
/// special mode. Custom recipes use the same five-step composition and can be
/// saved through `upsert` without changing the schema.
pub fn default_library() -> RecipeLibrary {
    let technical = Recipe {
        id: "technical-documentation-revision".to_string(),
        name: "Technical documentation revision".to_string(),
        description:
            "Read-only critique, structural review, a protected transformation and a review report."
                .to_string(),
        steps: vec![
            RecipeStep::critique("technical-critique", CritiqueRole::LanguageAndPower),
            RecipeStep::structure("technical-structure"),
            RecipeStep::transform(
                "technical-transform",
                "shorten-25",
                "Revise the selected technical documentation while preserving every technical statement, number, proper name and quoted passage.",
            ),
            RecipeStep::protected_spans("technical-protected-spans"),
            RecipeStep::diff_report("technical-diff-report"),
        ],
    };
    let clarity = Recipe {
        id: "clarity-and-tone-revision".to_string(),
        name: "Clarity and tone revision".to_string(),
        description:
            "A skeptical read followed by an explicitly approved softening transformation."
                .to_string(),
        steps: vec![
            RecipeStep::critique("clarity-critique", CritiqueRole::SkepticalReader),
            RecipeStep::transform(
                "clarity-transform",
                "soften",
                "Make the selected text clearer and less categorical without changing its claims.",
            ),
            RecipeStep::protected_spans("clarity-protected-spans"),
            RecipeStep::diff_report("clarity-diff-report"),
        ],
    };
    RecipeLibrary {
        recipes: vec![technical, clarity],
    }
}

/// Build a custom recipe from the current editor instruction and contract.
/// The standard composition keeps critique, structure, transformation,
/// protected-span validation and diff/report in one reusable definition.
pub fn custom_recipe(name: &str, instruction: &str, contract_id: &str) -> Result<Recipe, String> {
    let recipe = Recipe {
        id: uuid::Uuid::new_v4().to_string(),
        name: name.trim().to_string(),
        description: "Custom composition of the shipped writing controls.".to_string(),
        steps: vec![
            RecipeStep::critique("custom-critique", CritiqueRole::LanguageAndPower),
            RecipeStep::structure("custom-structure"),
            RecipeStep::transform("custom-transform", contract_id, instruction),
            RecipeStep::protected_spans("custom-protected-spans"),
            RecipeStep::diff_report("custom-diff-report"),
        ],
    };
    recipe.validate()?;
    Ok(recipe)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecipeRunStatus {
    Running,
    AwaitingApproval,
    Complete,
    Stopped,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeReport {
    pub step_id: String,
    pub kind: RecipeStepKind,
    pub text: String,
}

/// Session-local execution state. A transformation enters AwaitingApproval;
/// only `approve` advances beyond its adjacent protected/report steps.
/// Rejection and failure are terminal for that run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipeRun {
    pub id: String,
    pub recipe_id: String,
    pub step_index: usize,
    pub resume_index: usize,
    pub status: RecipeRunStatus,
    pub awaiting_step_id: Option<String>,
    pub reports: Vec<RecipeReport>,
}

/// The validation/report steps that may inspect a proposal before its
/// explicit approval. A following transformation is never included.
pub fn proposal_followups(recipe: &Recipe, step_index: usize) -> Vec<RecipeStep> {
    recipe
        .steps
        .get(step_index + 1..)
        .unwrap_or(&[])
        .iter()
        .take_while(|step| {
            matches!(
                step.kind,
                RecipeStepKind::ProtectedSpans | RecipeStepKind::DiffReport
            )
        })
        .cloned()
        .collect()
}

pub fn rule_summary(report: &ContractReport) -> String {
    report
        .rules
        .iter()
        .map(|rule| {
            let args: Vec<(&str, &str)> = rule
                .detail_args
                .iter()
                .map(|(key, value)| (key.as_str(), value.as_str()))
                .collect();
            format!("{}: {}", rule.label, i18n::t_fmt(&rule.detail, &args))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Revalidate the exact approved subset and its adjacent recipe checks. The
/// returned report describes only that subset; the original full-proposal
/// report remains untouched in history.
pub fn validate_approved_subset(
    contract: Option<&Contract>,
    original_source: &str,
    approved: &str,
    followups: &[RecipeStep],
    protected_passages: &[String],
) -> Result<(Option<ContractReport>, Vec<RecipeReport>), String> {
    let mut combined =
        contract.map(|contract| contracts::validate(contract, original_source, approved));
    let mut reports = Vec::new();
    for followup in followups {
        match followup.kind {
            RecipeStepKind::ProtectedSpans => {
                let passages = if followup.passages.is_empty() {
                    protected_passages
                } else {
                    &followup.passages
                };
                let protected =
                    validate_protected_passages(&followup.id, original_source, approved, passages)?;
                if let Some(existing) = combined.as_mut() {
                    existing.rules.extend(protected.rules.clone());
                } else {
                    combined = Some(protected.clone());
                }
                reports.push(RecipeReport {
                    step_id: followup.id.clone(),
                    kind: followup.kind,
                    text: rule_summary(&protected),
                });
            }
            RecipeStepKind::DiffReport => reports.push(RecipeReport {
                step_id: followup.id.clone(),
                kind: followup.kind,
                text: i18n::msgid("Diff and validation report ready for review").to_string(),
            }),
            _ => {}
        }
    }
    Ok((combined, reports))
}

impl RecipeRun {
    pub fn start(recipe: &Recipe) -> Result<Self, String> {
        recipe.validate()?;
        Ok(Self {
            id: uuid::Uuid::new_v4().to_string(),
            recipe_id: recipe.id.clone(),
            step_index: 0,
            resume_index: 0,
            status: RecipeRunStatus::Running,
            awaiting_step_id: None,
            reports: Vec::new(),
        })
    }

    pub fn current_step<'a>(&self, recipe: &'a Recipe) -> Option<&'a RecipeStep> {
        recipe.steps.get(self.step_index)
    }

    pub fn complete_read_only(
        &mut self,
        recipe: &Recipe,
        step_id: &str,
        text: String,
    ) -> Result<Option<RecipeStep>, String> {
        if self.status != RecipeRunStatus::Running {
            return Err("The recipe is not running".to_string());
        }
        let step = self
            .current_step(recipe)
            .ok_or_else(|| "The recipe step is already complete".to_string())?;
        if step.id != step_id || matches!(step.kind, RecipeStepKind::Transform) {
            return Err("The recipe step identity does not match".to_string());
        }
        self.reports.push(RecipeReport {
            step_id: step_id.to_string(),
            kind: step.kind,
            text,
        });
        self.step_index += 1;
        self.resume_index = self.step_index;
        if self.step_index >= recipe.steps.len() {
            self.status = RecipeRunStatus::Complete;
            Ok(None)
        } else {
            Ok(self.current_step(recipe).cloned())
        }
    }

    /// Pause at a transformation and identify the adjacent validation/report
    /// steps that may inspect the proposal without changing the document.
    pub fn await_proposal(
        &mut self,
        recipe: &Recipe,
        step_id: &str,
        reports: Vec<RecipeReport>,
    ) -> Result<(), String> {
        if self.status != RecipeRunStatus::Running {
            return Err("The recipe is not running".to_string());
        }
        let step = self
            .current_step(recipe)
            .ok_or_else(|| "The recipe step is already complete".to_string())?;
        if step.id != step_id || step.kind != RecipeStepKind::Transform {
            return Err("The recipe is not waiting for a transformation".to_string());
        }
        let followups = proposal_followups(recipe, self.step_index);
        for report in reports {
            if !followups.iter().any(|step| step.id == report.step_id) {
                return Err("A recipe report does not belong to the proposal follow-up".to_string());
            }
            self.reports.push(report);
        }
        self.resume_index = self.step_index + 1 + followups.len();
        self.status = RecipeRunStatus::AwaitingApproval;
        self.awaiting_step_id = Some(step_id.to_string());
        Ok(())
    }

    /// Replace the adjacent reports after a granular Apply approved. Step ids
    /// are unique within a recipe, so only this proposal's follow-up reports
    /// are replaced; earlier read-only reports remain intact.
    pub fn replace_proposal_reports(
        &mut self,
        recipe: &Recipe,
        step_id: &str,
        reports: Vec<RecipeReport>,
    ) -> Result<(), String> {
        if self.status != RecipeRunStatus::AwaitingApproval {
            return Err("The recipe is not awaiting approval".to_string());
        }
        let step = self
            .current_step(recipe)
            .ok_or_else(|| "The recipe step is already complete".to_string())?;
        if step.id != step_id || step.kind != RecipeStepKind::Transform {
            return Err("The recipe step identity does not match".to_string());
        }
        let followups = proposal_followups(recipe, self.step_index);
        let followup_ids: BTreeSet<&str> = followups.iter().map(|step| step.id.as_str()).collect();
        let report_ids: BTreeSet<&str> = reports
            .iter()
            .map(|report| report.step_id.as_str())
            .collect();
        if reports.len() != followups.len()
            || report_ids.len() != reports.len()
            || report_ids != followup_ids
        {
            return Err("A recipe report does not belong to the proposal follow-up".to_string());
        }
        self.reports
            .retain(|report| !followup_ids.contains(report.step_id.as_str()));
        self.reports.extend(reports);
        Ok(())
    }

    /// The only transition that continues after a transformation. The caller
    /// must invoke it after a successful Accept or Apply approved.
    pub fn approve(&mut self, recipe: &Recipe) -> Result<Option<RecipeStep>, String> {
        if self.status != RecipeRunStatus::AwaitingApproval {
            return Err("The recipe is not awaiting approval".to_string());
        }
        self.step_index = self.resume_index;
        self.awaiting_step_id = None;
        if self.step_index >= recipe.steps.len() {
            self.status = RecipeRunStatus::Complete;
            Ok(None)
        } else {
            self.status = RecipeRunStatus::Running;
            Ok(self.current_step(recipe).cloned())
        }
    }

    pub fn reject(&mut self) -> Result<(), String> {
        if self.status != RecipeRunStatus::AwaitingApproval {
            return Err("The recipe is not awaiting approval".to_string());
        }
        self.status = RecipeRunStatus::Stopped;
        self.awaiting_step_id = None;
        Ok(())
    }

    pub fn fail(&mut self) -> Result<(), String> {
        if self.status == RecipeRunStatus::Complete || self.status == RecipeRunStatus::Stopped {
            return Err("The recipe has already finished".to_string());
        }
        self.status = RecipeRunStatus::Failed;
        self.awaiting_step_id = None;
        Ok(())
    }
}

/// Mechanically check literal protected passages in a proposed replacement.
/// Counts are compared so duplication and deletion are both visible. The
/// report uses the existing contract-report surface; no semantic claim is
/// made beyond the exact string check.
pub fn validate_protected_passages(
    step_id: &str,
    source: &str,
    replacement: &str,
    passages: &[String],
) -> Result<ContractReport, String> {
    let mut seen = BTreeSet::new();
    let mut rules = Vec::new();
    for (index, passage) in passages.iter().enumerate() {
        if passage.is_empty() {
            return Err("A protected passage cannot be empty".to_string());
        }
        if !seen.insert(passage) {
            return Err("A protected passage is repeated".to_string());
        }
        let source_count = source.matches(passage).count();
        let replacement_count = replacement.matches(passage).count();
        let passed = source_count > 0 && source_count == replacement_count;
        let (status, detail) = if source_count == 0 {
            (
                RuleStatus::Violated,
                i18n::msgid("Protected passage {passage} is not present in the source"),
            )
        } else if passed {
            (
                RuleStatus::Passed,
                i18n::msgid("Protected passage {passage} preserved in the replacement"),
            )
        } else {
            (
                RuleStatus::Violated,
                i18n::msgid(
                    "Protected passage {passage} count changed in the replacement (source {source_count}, replacement {replacement_count})",
                ),
            )
        };
        rules.push(RuleResult {
            rule_id: format!("{step_id}-protected-{index}"),
            label: i18n::msgid("Protected passage preserved").to_string(),
            status,
            detail: detail.to_string(),
            detail_args: vec![
                ("passage".to_string(), passage.clone()),
                ("source_count".to_string(), source_count.to_string()),
                (
                    "replacement_count".to_string(),
                    replacement_count.to_string(),
                ),
            ],
        });
    }
    Ok(ContractReport {
        contract_id: format!("recipe:{step_id}"),
        contract_name: i18n::msgid("Recipe protected spans").to_string(),
        rules,
        budget: None,
    })
}

pub fn library_path() -> Option<PathBuf> {
    crate::config_dir().map(|dir| dir.join("workflow_recipes.json"))
}

static RECIPE_LOCK: Mutex<()> = Mutex::new(());

fn recipe_lock() -> MutexGuard<'static, ()> {
    RECIPE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Path-based loading is testable without touching the user's configuration.
/// A damaged file is an error and is never replaced or silently reseeded.
pub fn load_from(path: &Path) -> Result<RecipeLibrary, String> {
    if !path.exists() {
        return Ok(default_library());
    }
    let content = std::fs::read_to_string(path)
        .map_err(|error| format!("Cannot read recipes {}: {error}", path.display()))?;
    let library = serde_json::from_str::<RecipeLibrary>(&content)
        .map_err(|error| format!("Cannot parse recipes {}: {error}", path.display()))?;
    library.validate()?;
    Ok(library)
}

/// Atomic temp-file + rename save with owner-only permissions on Unix.
pub fn save_to(path: &Path, library: &RecipeLibrary) -> Result<(), String> {
    library.validate()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Cannot create recipe directory: {error}"))?;
    }
    let json = serde_json::to_string_pretty(library).map_err(|error| error.to_string())?;
    let tmp = path.with_extension("json.tmp");
    let result = std::fs::write(&tmp, json)
        .and_then(|_| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            }
            #[cfg(not(unix))]
            Ok(())
        })
        .and_then(|_| std::fs::rename(&tmp, path));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Cannot save recipes: {error}"));
    }
    Ok(())
}

pub fn load() -> Result<RecipeLibrary, String> {
    let path = library_path().ok_or("No config dir resolvable")?;
    let _guard = recipe_lock();
    if !path.exists() {
        let library = default_library();
        save_to(&path, &library)?;
        return Ok(library);
    }
    load_from(&path)
}

pub fn save(library: &RecipeLibrary) -> Result<(), String> {
    let path = library_path().ok_or("No config dir resolvable")?;
    let _guard = recipe_lock();
    save_to(&path, library)
}

/// Insert or replace by stable id in one locked transaction. Unknown role or
/// contract references are rejected before the file changes.
pub fn upsert(recipe: Recipe) -> Result<Recipe, String> {
    recipe.validate()?;
    let path = library_path().ok_or("No config dir resolvable")?;
    let _guard = recipe_lock();
    let mut library = if path.exists() {
        load_from(&path)?
    } else {
        default_library()
    };
    if let Some(existing) = library.recipes.iter_mut().find(|item| item.id == recipe.id) {
        *existing = recipe.clone();
    } else {
        library.recipes.push(recipe.clone());
    }
    library.validate()?;
    save_to(&path, &library)?;
    Ok(recipe)
}

pub fn remove(id: &str) -> Result<bool, String> {
    let path = library_path().ok_or("No config dir resolvable")?;
    let _guard = recipe_lock();
    let mut library = load_from(&path)?;
    let original_len = library.recipes.len();
    library.recipes.retain(|recipe| recipe.id != id);
    if library.recipes.len() == original_len {
        return Ok(false);
    }
    save_to(&path, &library)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "re-gestalt-recipes-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_have_stable_ids_and_valid_references() {
        let library = default_library();
        library.validate().unwrap();
        assert_eq!(library.recipes[0].id, "technical-documentation-revision");
        assert_eq!(
            library.recipes[0].steps[2].contract().unwrap().id,
            "shorten-25"
        );
        assert_eq!(
            library.recipes[0].steps[0].role().unwrap(),
            CritiqueRole::LanguageAndPower
        );
    }

    #[test]
    fn unknown_references_fail_closed() {
        let mut recipe = default_library().recipes.remove(0);
        recipe.steps[0].role = Some("not-a-role".to_string());
        assert!(recipe.validate().is_err());
        let mut recipe = default_library().recipes.remove(0);
        recipe.steps[2].contract_id = Some("not-a-contract".to_string());
        assert!(recipe.validate().is_err());
    }

    #[test]
    fn duplicate_recipe_and_step_ids_are_rejected() {
        let mut library = default_library();
        library.recipes.push(library.recipes[0].clone());
        assert!(library.validate().is_err());
        let mut recipe = default_library().recipes.remove(0);
        recipe.steps[1].id = recipe.steps[0].id.clone();
        assert!(recipe.validate().is_err());
    }

    #[test]
    fn model_overrides_reject_surrounding_whitespace() {
        let mut recipe = default_library().recipes.remove(0);
        recipe.steps[0].model = Some(" local-model ".to_string());
        assert!(recipe.validate().is_err());
        recipe.steps[0].model = Some("local-model".to_string());
        assert!(recipe.validate().is_ok());
    }

    #[test]
    fn json_round_trip_preserves_ids_and_steps() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("recipes.json");
        let library = default_library();
        save_to(&path, &library).unwrap();
        assert_eq!(load_from(&path).unwrap(), library);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_file_is_preserved_not_reseeded() {
        let dir = temp_dir("damaged");
        let path = dir.join("recipes.json");
        std::fs::write(&path, "not json").unwrap();
        assert!(load_from(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn custom_recipe_gets_a_fresh_stable_id() {
        let first = custom_recipe("My recipe", "Make this precise", "shorten-25").unwrap();
        let second = custom_recipe("My recipe", "Make this precise", "shorten-25").unwrap();
        assert_ne!(first.id, second.id);
        assert_eq!(first.steps[2].contract_id.as_deref(), Some("shorten-25"));
    }

    #[test]
    fn transformation_waits_and_rejection_does_not_advance() {
        let recipe = default_library().recipes.remove(0);
        let mut run = RecipeRun::start(&recipe).unwrap();
        let first = run.current_step(&recipe).unwrap().clone();
        run.complete_read_only(&recipe, &first.id, "report".to_string())
            .unwrap();
        let second = run.current_step(&recipe).unwrap().clone();
        run.complete_read_only(&recipe, &second.id, "structure".to_string())
            .unwrap();
        let transform = run.current_step(&recipe).unwrap().clone();
        run.await_proposal(&recipe, &transform.id, Vec::new())
            .unwrap();
        assert_eq!(run.status, RecipeRunStatus::AwaitingApproval);
        assert!(run.approve(&recipe).is_ok());
        assert_eq!(run.status, RecipeRunStatus::Complete);

        let mut run = RecipeRun::start(&recipe).unwrap();
        run.step_index = 2;
        run.await_proposal(&recipe, &transform.id, Vec::new())
            .unwrap();
        run.reject().unwrap();
        assert_eq!(run.status, RecipeRunStatus::Stopped);
        assert!(run.approve(&recipe).is_err());
    }

    #[test]
    fn approval_skips_only_adjacent_validation_and_report_steps() {
        let mut recipe = default_library().recipes.remove(0);
        recipe.steps.push(RecipeStep::transform(
            "second-transform",
            "shorten-25",
            "Make a second explicit change",
        ));
        let mut run = RecipeRun::start(&recipe).unwrap();
        run.step_index = 2;
        run.await_proposal(&recipe, "technical-transform", Vec::new())
            .unwrap();
        assert_eq!(run.resume_index, 5);
        let next = run.approve(&recipe).unwrap().unwrap();
        assert_eq!(next.id, "second-transform");
        assert_eq!(run.status, RecipeRunStatus::Running);
    }

    #[test]
    fn read_only_completion_rejects_a_transform_step() {
        let recipe = default_library().recipes.remove(0);
        let mut run = RecipeRun::start(&recipe).unwrap();
        run.step_index = 2;
        assert!(
            run.complete_read_only(&recipe, "technical-transform", "report".to_string())
                .is_err()
        );
        assert_eq!(run.status, RecipeRunStatus::Running);
    }

    #[test]
    fn approved_subset_revalidates_contract_and_recipe_reports() {
        let mut protected = RecipeStep::protected_spans("protected");
        protected.passages = vec!["c".to_string()];
        let recipe = Recipe {
            id: "subset-recipe".to_string(),
            name: "Subset recipe".to_string(),
            description: String::new(),
            steps: vec![
                RecipeStep::transform("transform", "shorten-25", "Shorten"),
                protected,
                RecipeStep::diff_report("diff"),
            ],
        };
        let contract = recipe.steps[0].contract().unwrap();
        let (report, reports) =
            validate_approved_subset(Some(&contract), "a b c", "a x c", &recipe.steps[1..], &[])
                .unwrap();
        let report = report.unwrap();
        assert!(
            report
                .rules
                .iter()
                .any(|rule| rule.rule_id == "length-target")
        );
        assert!(
            report
                .rules
                .iter()
                .any(|rule| rule.rule_id == "protected-protected-0")
        );
        assert_eq!(reports.len(), 2);

        let mut run = RecipeRun::start(&recipe).unwrap();
        run.await_proposal(&recipe, "transform", reports.clone())
            .unwrap();
        assert!(
            run.replace_proposal_reports(&recipe, "transform", reports[..1].to_vec())
                .is_err()
        );
        run.replace_proposal_reports(&recipe, "transform", reports.clone())
            .unwrap();
        run.replace_proposal_reports(&recipe, "transform", reports)
            .unwrap();
        assert_eq!(run.reports.len(), 2);
        assert!(run.approve(&recipe).is_ok());
        assert_eq!(run.status, RecipeRunStatus::Complete);
    }

    #[test]
    fn approved_subset_surfaces_a_new_protected_passage_violation() {
        let mut protected = RecipeStep::protected_spans("protected");
        protected.passages = vec!["SECRET".to_string()];
        let followups = vec![protected];
        let source = "SECRET A SECRET";
        let full = "X A SECRET SECRET";
        let (full_report, _) =
            validate_approved_subset(None, source, full, &followups, &[]).unwrap();
        assert!(!full_report.unwrap().has_violations());

        let approved = "X A SECRET";
        let (subset_report, _) =
            validate_approved_subset(None, source, approved, &followups, &[]).unwrap();
        assert!(subset_report.unwrap().has_violations());
    }

    #[test]
    fn protected_spans_use_character_safe_exact_strings() {
        let passages = vec!["Gr\u{fc}\u{df}e".to_string(), "42".to_string()];
        let report = validate_protected_passages(
            "step",
            "Gr\u{fc}\u{df}e 42",
            "Gr\u{fc}\u{df}e 42",
            &passages,
        )
        .unwrap();
        assert!(
            report
                .rules
                .iter()
                .all(|rule| rule.status == RuleStatus::Passed)
        );
        let report =
            validate_protected_passages("step", "Gr\u{fc}\u{df}e 42", "Gr\u{fc}\u{df}e", &passages)
                .unwrap();
        assert!(report.has_violations());
        assert!(
            validate_protected_passages("step", "source", "source", &["".to_string()]).is_err()
        );
    }

    #[test]
    fn protected_report_can_be_merged_without_losing_contract_rules() {
        let contract = contracts::shorten_contract();
        let mut report = contracts::validate(&contract, "42", "42");
        let protected =
            validate_protected_passages("step", "42", "42", &["42".to_string()]).unwrap();
        report.rules.extend(protected.rules);
        assert_eq!(report.rules.len(), contract.rules.len() + 1);
        assert!(
            report
                .rules
                .iter()
                .any(|rule| rule.rule_id == "step-protected-0")
        );
    }

    #[test]
    fn read_only_only_recipes_complete_without_a_transform_preflight() {
        let mut recipe = default_library().recipes.remove(0);
        recipe.steps = vec![
            RecipeStep::critique("read-only-critique", CritiqueRole::SkepticalReader),
            RecipeStep::structure("read-only-structure"),
        ];
        recipe.validate().unwrap();
        let mut run = RecipeRun::start(&recipe).unwrap();
        let first = run.current_step(&recipe).unwrap().clone();
        run.complete_read_only(&recipe, &first.id, "critique".to_string())
            .unwrap();
        let second = run.current_step(&recipe).unwrap().clone();
        run.complete_read_only(&recipe, &second.id, "structure".to_string())
            .unwrap();
        assert_eq!(run.status, RecipeRunStatus::Complete);
    }

    #[test]
    fn invalid_recipe_save_leaves_the_last_valid_file_untouched() {
        let dir = temp_dir("atomic");
        let path = dir.join("recipes.json");
        let library = default_library();
        save_to(&path, &library).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        let mut invalid = library;
        invalid.recipes[0].steps.clear();
        assert!(save_to(&path, &invalid).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        assert!(!path.with_extension("json.tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
