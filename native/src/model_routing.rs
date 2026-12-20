// model_routing.rs — explicit model selection for workflow steps (AW-B10).
//
// The global model remains the fallback. A step override is stored as a stable
// id and resolved into a cloned AIConfig before the shared transport is called;
// no API keys or provider credentials are part of this routing state.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

use crate::ai::AIConfig;
use crate::i18n;
use crate::prompt_build::PromptSelections;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WorkflowStep {
    ToneDetection,
    Question,
    Variants,
    Critique,
    Transform,
    Plan,
    Tournament,
    Recipe,
    Styleguide,
}

impl WorkflowStep {
    pub const ALL: [Self; 9] = [
        Self::ToneDetection,
        Self::Question,
        Self::Variants,
        Self::Critique,
        Self::Transform,
        Self::Plan,
        Self::Tournament,
        Self::Recipe,
        Self::Styleguide,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::ToneDetection => "tone-detection",
            Self::Question => "question",
            Self::Variants => "variants",
            Self::Critique => "critique",
            Self::Transform => "transform",
            Self::Plan => "plan",
            Self::Tournament => "tournament",
            Self::Recipe => "recipe",
            Self::Styleguide => "reverse-styleguide",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ToneDetection => i18n::msgid("Tone detection"),
            Self::Question => i18n::msgid("Questions"),
            Self::Variants => i18n::msgid("Variants"),
            Self::Critique => i18n::msgid("Critique"),
            Self::Transform => i18n::msgid("Transformations"),
            Self::Plan => i18n::msgid("Plans"),
            Self::Tournament => i18n::msgid("Tournament"),
            Self::Recipe => i18n::msgid("Recipes"),
            Self::Styleguide => i18n::msgid("Reverse styleguide"),
        }
    }

    fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|step| step.id() == id)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRouting {
    #[serde(default)]
    overrides: BTreeMap<String, String>,
}

impl ModelRouting {
    pub fn validate(&self) -> Result<(), String> {
        for (step, model) in &self.overrides {
            if WorkflowStep::from_id(step).is_none() {
                return Err(format!("Unknown workflow model step: {step}"));
            }
            if model.trim().is_empty() {
                return Err(format!("Workflow model override for {step} is empty"));
            }
            if model != model.trim() {
                return Err(format!(
                    "Workflow model override for {step} must not have surrounding whitespace"
                ));
            }
        }
        Ok(())
    }

    pub fn set(&mut self, step: WorkflowStep, model: &str) -> Result<(), String> {
        if model.trim().is_empty() {
            return Err("A workflow model override cannot be empty".to_string());
        }
        if model != model.trim() {
            return Err(
                "A workflow model override must not have surrounding whitespace".to_string(),
            );
        }
        self.overrides
            .insert(step.id().to_string(), model.to_string());
        Ok(())
    }

    pub fn clear(&mut self, step: WorkflowStep) {
        self.overrides.remove(step.id());
    }

    pub fn clear_all(&mut self) {
        self.overrides.clear();
    }

    pub fn model(&self, step: WorkflowStep) -> Option<&str> {
        self.overrides.get(step.id()).map(String::as_str)
    }

    /// Resolve one step without mutating the caller's configuration. An
    /// override always wins over the global model; no other field is changed.
    pub fn resolve(&self, mut config: AIConfig, step: WorkflowStep) -> AIConfig {
        if let Some(model) = self.model(step) {
            config.model = model.to_string();
        }
        config
    }

    /// A recipe's own stable step override is more specific than both the
    /// generic recipe entry and the workflow-step entry. Empty overrides fail
    /// closed before transport.
    pub fn resolve_recipe_step(
        &self,
        mut config: AIConfig,
        workflow_step: WorkflowStep,
        recipe_model: Option<&str>,
    ) -> Result<AIConfig, String> {
        config = self.resolve(config, WorkflowStep::Recipe);
        config = self.resolve(config, workflow_step);
        if let Some(model) = recipe_model {
            if model.trim().is_empty() {
                return Err("A recipe model override cannot be empty".to_string());
            }
            if model != model.trim() {
                return Err(
                    "A recipe model override must not have surrounding whitespace".to_string(),
                );
            }
            config.model = model.to_string();
        }
        Ok(config)
    }
}

/// The complete in-memory identity of one resolved analysis request. It is
/// deliberately not serialized: provider credentials and request context stay
/// out of durable routing state. The editor compares a fresh resolution with
/// this snapshot before accepting a late tone/styleguide result.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedRequestSnapshot {
    pub config: AIConfig,
    pub selections: PromptSelections,
}

impl ResolvedRequestSnapshot {
    pub fn new(config: AIConfig, selections: PromptSelections) -> Self {
        Self { config, selections }
    }

    pub fn matches(&self, config: &AIConfig, selections: &PromptSelections) -> bool {
        self.config == *config && self.selections == *selections
    }
}

pub fn routing_path() -> Option<PathBuf> {
    crate::config_dir().map(|dir| dir.join("model_routing.json"))
}

static ROUTING_LOCK: Mutex<()> = Mutex::new(());

fn routing_lock() -> MutexGuard<'static, ()> {
    ROUTING_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Path-based loading is testable without touching the user's configuration.
/// A damaged file is an error and is never replaced or silently reseeded.
pub fn load_from(path: &Path) -> Result<ModelRouting, String> {
    if !path.exists() {
        return Ok(ModelRouting::default());
    }
    let content = std::fs::read_to_string(path)
        .map_err(|error| format!("Cannot read model routing {}: {error}", path.display()))?;
    let routing = serde_json::from_str::<ModelRouting>(&content)
        .map_err(|error| format!("Cannot parse model routing {}: {error}", path.display()))?;
    routing.validate()?;
    Ok(routing)
}

/// Atomic temp-file + rename save with owner-only permissions on Unix.
pub fn save_to(path: &Path, routing: &ModelRouting) -> Result<(), String> {
    routing.validate()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("Cannot create model routing directory: {error}"))?;
    }
    let json = serde_json::to_string_pretty(routing).map_err(|error| error.to_string())?;
    let tmp = path.with_extension("json.tmp");
    let result = std::fs::write(&tmp, json)
        .and_then(|()| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
            }
            #[cfg(not(unix))]
            Ok(())
        })
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(error) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Cannot save model routing: {error}"));
    }
    Ok(())
}

pub fn load() -> Result<ModelRouting, String> {
    let path = routing_path().ok_or("No config dir resolvable")?;
    let _guard = routing_lock();
    load_from(&path)
}

pub fn save(routing: &ModelRouting) -> Result<(), String> {
    let path = routing_path().ok_or("No config dir resolvable")?;
    let _guard = routing_lock();
    save_to(&path, routing)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> AIConfig {
        AIConfig {
            model: "global-model".to_string(),
            ..AIConfig::default()
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "re-gestalt-routing-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn overrides_are_stable_and_do_not_touch_other_fields() {
        let mut routing = ModelRouting::default();
        routing
            .set(WorkflowStep::ToneDetection, "local-fast")
            .unwrap();
        routing
            .set(WorkflowStep::Critique, "reasoning-large")
            .unwrap();
        let resolved = routing.resolve(config(), WorkflowStep::ToneDetection);
        assert_eq!(resolved.model, "local-fast");
        assert_eq!(resolved.api_endpoint, config().api_endpoint);
        assert_eq!(resolved.api_key, config().api_key);
        assert_eq!(
            routing.model(WorkflowStep::Critique),
            Some("reasoning-large")
        );
        assert_eq!(routing.model(WorkflowStep::Question), None);
    }

    #[test]
    fn recipe_override_has_precedence_and_clear_restores_global() {
        let mut routing = ModelRouting::default();
        routing.set(WorkflowStep::Recipe, "recipe-model").unwrap();
        let resolved = routing
            .resolve_recipe_step(config(), WorkflowStep::Transform, Some("step-model"))
            .unwrap();
        assert_eq!(resolved.model, "step-model");
        let resolved = routing
            .resolve_recipe_step(config(), WorkflowStep::Transform, None)
            .unwrap();
        assert_eq!(resolved.model, "recipe-model");
        routing.clear(WorkflowStep::Recipe);
        assert_eq!(
            routing.resolve(config(), WorkflowStep::Recipe).model,
            "global-model"
        );
        assert!(
            routing
                .resolve_recipe_step(config(), WorkflowStep::Transform, Some(" "))
                .is_err()
        );
        assert!(
            routing
                .resolve_recipe_step(config(), WorkflowStep::Transform, Some(" step-model "))
                .is_err()
        );
    }

    #[test]
    fn empty_and_unknown_overrides_are_rejected() {
        let mut routing = ModelRouting::default();
        assert!(routing.set(WorkflowStep::Question, "  ").is_err());
        assert!(routing.set(WorkflowStep::Question, " local ").is_err());
        assert!(routing.model(WorkflowStep::Question).is_none());
        let damaged: ModelRouting =
            serde_json::from_str(r#"{"overrides":{"unknown-step":"model","question":"local"}}"#)
                .unwrap();
        assert!(damaged.validate().is_err());
        let whitespace: ModelRouting =
            serde_json::from_str(r#"{"overrides":{"question":" local "}}"#).unwrap();
        assert!(whitespace.validate().is_err());
    }

    #[test]
    fn resolved_request_snapshot_rejects_changed_config_or_selections() {
        let config = config();
        let selections = PromptSelections {
            request_tab_id: Some(7),
            ..Default::default()
        };
        let snapshot = ResolvedRequestSnapshot::new(config.clone(), selections.clone());
        assert!(snapshot.matches(&config, &selections));

        let mut changed_config = config.clone();
        changed_config.model = "other-model".to_string();
        assert!(!snapshot.matches(&changed_config, &selections));
        changed_config = config.clone();
        changed_config.api_endpoint = "http://127.0.0.1:2/v1".to_string();
        assert!(!snapshot.matches(&changed_config, &selections));

        let changed_selections = PromptSelections {
            request_tab_id: Some(8),
            ..Default::default()
        };
        assert!(!snapshot.matches(&config, &changed_selections));
    }

    #[test]
    fn routing_store_round_trips_and_preserves_damaged_files() {
        let dir = temp_dir("store");
        let path = dir.join("model_routing.json");
        let mut routing = ModelRouting::default();
        routing.set(WorkflowStep::Plan, "plan-model").unwrap();
        save_to(&path, &routing).unwrap();
        assert_eq!(load_from(&path).unwrap(), routing);
        let before = std::fs::read_to_string(&path).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert!(load_from(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
        std::fs::write(&path, before).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
