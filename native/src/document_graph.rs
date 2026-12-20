// document_graph.rs — persistent directed history for document revisions,
// variants and syntheses (AW-B07).
//
// A graph is keyed by the editor document. Every node owns its source text;
// creating a branch or synthesis only adds a node and never mutates a parent.
// The store uses the existing XDG JSON pattern: one atomic file, owner-only
// permissions on Unix, and a damaged file is preserved rather than replaced.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::config_dir;
use crate::rationale::Rationale;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DocumentNodeKind {
    Revision,
    Variant,
    Synthesis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentNode {
    pub id: String,
    pub title: String,
    pub content: String,
    pub kind: DocumentNodeKind,
    pub parents: Vec<String>,
    pub created_at: u64,
    /// Optional AW-B11 write rationale. Old graph files omit this field and
    /// remain valid; new nodes can carry it without changing graph lineage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rationale: Option<Rationale>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentGraph {
    pub document_key: String,
    pub nodes: Vec<DocumentNode>,
}

impl DocumentGraph {
    pub fn new(document_key: impl Into<String>) -> Self {
        Self {
            document_key: document_key.into(),
            nodes: Vec::new(),
        }
    }

    /// Add an already identified node. Parent ids must identify existing
    /// nodes, which keeps newly created edges acyclic.
    pub fn add_node(&mut self, node: DocumentNode) -> Result<(), String> {
        if self.nodes.iter().any(|existing| existing.id == node.id) {
            return Err(format!("Duplicate document node id: {}", node.id));
        }
        if node.parents.iter().any(|parent| parent == &node.id) {
            return Err("A document node cannot be its own parent".to_string());
        }
        let known: BTreeSet<&str> = self.nodes.iter().map(|n| n.id.as_str()).collect();
        if let Some(missing) = node
            .parents
            .iter()
            .find(|parent| !known.contains(parent.as_str()))
        {
            return Err(format!("Unknown document parent id: {missing}"));
        }
        let mut unique_parents = BTreeSet::new();
        if !node
            .parents
            .iter()
            .all(|parent| unique_parents.insert(parent))
        {
            return Err("A document node cannot repeat a parent".to_string());
        }
        if let Some(rationale) = &node.rationale {
            rationale.validate_for_content(&node.content)?;
        }
        self.validate_rationale_provenance(&node)?;
        self.nodes.push(node);
        Ok(())
    }

    pub fn root(
        &mut self,
        title: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<DocumentNode, String> {
        self.create_node(title, content, DocumentNodeKind::Revision, vec![])
    }

    pub fn revise(
        &mut self,
        parent_id: &str,
        title: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<DocumentNode, String> {
        self.create_node(
            title,
            content,
            DocumentNodeKind::Revision,
            vec![parent_id.to_string()],
        )
    }

    pub fn branch(
        &mut self,
        parent_id: &str,
        title: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<DocumentNode, String> {
        self.create_node(
            title,
            content,
            DocumentNodeKind::Variant,
            vec![parent_id.to_string()],
        )
    }

    pub fn synthesize(
        &mut self,
        parent_ids: &[String],
        title: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<DocumentNode, String> {
        if parent_ids.len() < 2 {
            return Err("A synthesis needs at least two parent nodes".to_string());
        }
        self.create_node(
            title,
            content,
            DocumentNodeKind::Synthesis,
            parent_ids.to_vec(),
        )
    }

    fn create_node(
        &mut self,
        title: impl Into<String>,
        content: impl Into<String>,
        kind: DocumentNodeKind,
        parents: Vec<String>,
    ) -> Result<DocumentNode, String> {
        let node = DocumentNode {
            id: Uuid::new_v4().to_string(),
            title: title.into(),
            content: content.into(),
            kind,
            parents,
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| format!("System clock is before the Unix epoch: {e}"))?
                .as_secs(),
            rationale: None,
        };
        self.add_node(node.clone())?;
        Ok(node)
    }

    /// Add a caller-identified node, returning an existing node when the
    /// same stable id is submitted again. Parent validation is shared with
    /// all other node creation paths.
    pub fn add_identified(
        &mut self,
        node_id: &str,
        parent_ids: &[String],
        title: &str,
        content: &str,
        kind: DocumentNodeKind,
    ) -> Result<DocumentNode, String> {
        self.add_identified_with_rationale(node_id, parent_ids, title, content, kind, None)
    }

    /// Add a caller-identified node with an optional write rationale. The
    /// existing idempotency and parent checks are shared with all graph nodes;
    /// a retry never rewrites an existing rationale or lineage.
    pub fn add_identified_with_rationale(
        &mut self,
        node_id: &str,
        parent_ids: &[String],
        title: &str,
        content: &str,
        kind: DocumentNodeKind,
        rationale: Option<Rationale>,
    ) -> Result<DocumentNode, String> {
        if node_id.trim().is_empty() {
            return Err("A document node id cannot be empty".to_string());
        }
        if let Some(existing) = self.node(node_id) {
            // No-rationale callers retain the original idempotent root and
            // variant behavior. Once a rationale is involved, a retry must
            // describe the same node; otherwise it could report a successful
            // write while silently keeping different persisted content.
            if (existing.rationale.is_some() || rationale.is_some())
                && (existing.content != content
                    || existing.kind != kind
                    || existing.parents.as_slice() != parent_ids
                    || existing.rationale.as_ref() != rationale.as_ref())
            {
                return Err(
                    "The existing document node does not match the requested rationale".to_string(),
                );
            }
            return Ok(existing.clone());
        }
        let node = DocumentNode {
            id: node_id.to_string(),
            title: title.to_string(),
            content: content.to_string(),
            kind,
            parents: parent_ids.to_vec(),
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|e| format!("System clock is before the Unix epoch: {e}"))?
                .as_secs(),
            rationale,
        };
        self.add_node(node.clone())?;
        Ok(node)
    }

    /// Append the one permitted rollback mutation to an in-memory graph.
    /// The target must still be the current head and its original rationale
    /// must still describe both snapshots. Rule results are copied from the
    /// target; they are not presented as a new rollback validation.
    pub fn append_rollback(
        &mut self,
        target_id: &str,
        node_id: &str,
        title: &str,
        content: &str,
        rationale: Rationale,
    ) -> Result<DocumentNode, String> {
        use crate::rationale::{RationaleDecision, RationaleSource};

        if rationale.source != RationaleSource::Rollback
            || rationale.decision != RationaleDecision::Rollback
        {
            return Err("A rollback node needs rollback source and decision".to_string());
        }
        rationale.validate_for_content(content)?;
        if self.node(node_id).is_some() {
            return Err("The rollback node id already exists".to_string());
        }
        let head = self
            .latest_revision()
            .ok_or_else(|| "The document has no current revision head".to_string())?;
        if head.id != target_id {
            return Err("Rollback target is not the current revision head".to_string());
        }
        let target = self
            .node(target_id)
            .ok_or_else(|| "The selected revision does not exist".to_string())?;
        let original = target
            .rationale
            .as_ref()
            .ok_or_else(|| "This revision has no rationale for rollback".to_string())?;
        original.validate_for_content(&target.content)?;
        if rationale.source_id != target_id {
            return Err("The rollback source must identify the target revision".to_string());
        }
        if rationale.before != original.after || rationale.after != original.before {
            return Err("The rollback snapshots do not match the target rationale".to_string());
        }
        if rationale.before == rationale.after {
            return Err("A rollback cannot be a no-op".to_string());
        }
        if rationale.rules != original.rules {
            return Err(
                "Rollback rule results must be copied from the target revision".to_string(),
            );
        }
        if rationale.model_explanation.is_some() {
            return Err("A rollback cannot invent a model explanation".to_string());
        }
        self.add_identified_with_rationale(
            node_id,
            &[target_id.to_string()],
            title,
            content,
            DocumentNodeKind::Revision,
            Some(rationale),
        )
    }

    /// Validate the provenance of a persisted rollback independently of the
    /// UI. A rollback may refer to an older target after later revisions were
    /// appended, but its parent, snapshots and copied rule results must still
    /// describe that exact target. The current-head requirement belongs only
    /// to `append_rollback`, where a new rollback is being created.
    fn validate_rationale_provenance(&self, node: &DocumentNode) -> Result<(), String> {
        use crate::rationale::RationaleSource;

        let Some(rationale) = &node.rationale else {
            return Ok(());
        };
        if rationale.source != RationaleSource::Rollback {
            return Ok(());
        }
        if node.kind != DocumentNodeKind::Revision {
            return Err("A rollback must be stored as a revision".to_string());
        }
        if rationale.model_explanation.is_some() {
            return Err("A rollback cannot contain a model explanation".to_string());
        }
        if node.parents.len() != 1 || node.parents[0] != rationale.source_id {
            return Err("A rollback parent must be its source revision".to_string());
        }
        if rationale.source_id == node.id {
            return Err("A rollback cannot be its own source".to_string());
        }
        let target = self
            .node(&rationale.source_id)
            .ok_or_else(|| "The rollback source revision does not exist".to_string())?;
        if target.kind != DocumentNodeKind::Revision {
            return Err("The rollback source must be a revision".to_string());
        }
        let original = target
            .rationale
            .as_ref()
            .ok_or_else(|| "The rollback source has no rationale".to_string())?;
        original
            .validate_for_content(&target.content)
            .map_err(|error| format!("The rollback source rationale is invalid: {error}"))?;
        if rationale.before != original.after || rationale.after != original.before {
            return Err("The rollback snapshots do not match the target revision".to_string());
        }
        if rationale.rules != original.rules {
            return Err(
                "Rollback rule results must be copied from the target revision".to_string(),
            );
        }
        Ok(())
    }

    pub fn node(&self, id: &str) -> Option<&DocumentNode> {
        self.nodes.iter().find(|node| node.id == id)
    }

    /// The most recently added revision is the current document head. Variant
    /// and synthesis nodes are alternatives and do not become the head until
    /// the editor explicitly accepts a revision from them.
    pub fn latest_revision(&self) -> Option<&DocumentNode> {
        self.nodes
            .iter()
            .rev()
            .find(|node| node.kind == DocumentNodeKind::Revision)
    }

    pub fn children(&self, id: &str) -> Vec<&DocumentNode> {
        self.nodes
            .iter()
            .filter(|node| node.parents.iter().any(|parent| parent == id))
            .collect()
    }

    /// All ancestors, excluding the node itself. The result is sorted by id
    /// so callers get deterministic output without depending on insertion
    /// order in the JSON file.
    pub fn ancestors(&self, id: &str) -> BTreeSet<String> {
        let mut result = BTreeSet::new();
        let mut pending: VecDeque<String> = self
            .node(id)
            .map(|node| node.parents.clone())
            .unwrap_or_default()
            .into();
        while let Some(current) = pending.pop_front() {
            if !result.insert(current.clone()) {
                continue;
            }
            if let Some(node) = self.node(&current) {
                pending.extend(node.parents.iter().cloned());
            }
        }
        result
    }

    /// All descendants, excluding the node itself.
    pub fn descendants(&self, id: &str) -> BTreeSet<String> {
        let mut result = BTreeSet::new();
        let mut pending: VecDeque<String> = self
            .children(id)
            .into_iter()
            .map(|n| n.id.clone())
            .collect();
        while let Some(current) = pending.pop_front() {
            if !result.insert(current.clone()) {
                continue;
            }
            pending.extend(self.children(&current).into_iter().map(|n| n.id.clone()));
        }
        result
    }

    /// A root-to-node path, or `None` when the id is unknown. With multiple
    /// parents the lexicographically first available parent is chosen; the
    /// full ancestry remains available through `ancestors`.
    pub fn path_to_root(&self, id: &str) -> Option<Vec<String>> {
        let mut path = Vec::new();
        let mut seen = BTreeSet::new();
        let mut current = id.to_string();
        loop {
            if !seen.insert(current.clone()) {
                return None;
            }
            let node = self.node(&current)?;
            path.push(current.clone());
            let Some(parent) = node.parents.iter().min() else {
                path.reverse();
                return Some(path);
            };
            current = parent.clone();
        }
    }

    /// Validate imported or persisted data before it is used by the UI.
    pub fn validate(&self) -> Result<(), String> {
        let ids: BTreeSet<&str> = self.nodes.iter().map(|node| node.id.as_str()).collect();
        if ids.len() != self.nodes.len() {
            return Err("The document graph contains duplicate node ids".to_string());
        }
        for node in &self.nodes {
            if let Some(rationale) = &node.rationale {
                rationale
                    .validate_for_content(&node.content)
                    .map_err(|error| {
                        format!("Node {} has an invalid rationale: {error}", node.id)
                    })?;
            }
            self.validate_rationale_provenance(node).map_err(|error| {
                format!("Node {} has invalid rollback provenance: {error}", node.id)
            })?;
            if node
                .parents
                .iter()
                .any(|parent| !ids.contains(parent.as_str()))
            {
                return Err(format!("Node {} has an unknown parent", node.id));
            }
            if node.parents.iter().any(|parent| parent == &node.id) {
                return Err(format!("Node {} is its own parent", node.id));
            }
            let mut parents = BTreeSet::new();
            if !node.parents.iter().all(|parent| parents.insert(parent)) {
                return Err(format!("Node {} repeats a parent", node.id));
            }
        }
        // A persisted file can be edited outside the app. Reject cycles instead
        // of allowing ancestor traversal to recurse forever.
        for node in &self.nodes {
            if self.reaches(node.id.as_str(), node.id.as_str(), &mut BTreeSet::new()) {
                return Err(format!(
                    "The document graph contains a cycle at {}",
                    node.id
                ));
            }
        }
        Ok(())
    }

    fn reaches(&self, from: &str, target: &str, visited: &mut BTreeSet<String>) -> bool {
        if !visited.insert(from.to_string()) {
            return false;
        }
        let Some(node) = self.node(from) else {
            return false;
        };
        node.parents
            .iter()
            .any(|parent| parent == target || self.reaches(parent, target, visited))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DocumentGraphStore {
    pub graphs: Vec<DocumentGraph>,
}

impl DocumentGraphStore {
    pub fn graph(&self, document_key: &str) -> Option<&DocumentGraph> {
        self.graphs
            .iter()
            .find(|graph| graph.document_key == document_key)
    }

    pub fn graph_mut(&mut self, document_key: &str) -> &mut DocumentGraph {
        if let Some(index) = self
            .graphs
            .iter()
            .position(|graph| graph.document_key == document_key)
        {
            return &mut self.graphs[index];
        }
        self.graphs.push(DocumentGraph::new(document_key));
        self.graphs.last_mut().expect("a graph was just inserted")
    }

    /// Move a document's graph when Save As changes its persistent identity.
    /// Node ids and parent edges stay stable except for the path-derived root
    /// id, which is rewritten in both directions. An existing destination is
    /// never overwritten or merged implicitly.
    pub fn move_graph(
        &mut self,
        old_key: &str,
        new_key: &str,
        old_root_id: &str,
        new_root_id: &str,
    ) -> Result<(), String> {
        if old_key == new_key {
            return Ok(());
        }
        let Some(index) = self
            .graphs
            .iter()
            .position(|graph| graph.document_key == old_key)
        else {
            if self.graph(new_key).is_some() {
                return Err(format!(
                    "Cannot move a missing source graph onto the existing destination {new_key}"
                ));
            }
            return Ok(());
        };
        if self.graph(new_key).is_some() {
            return Err(format!("A document graph already exists for {new_key}"));
        }
        let mut graph = self.graphs.remove(index);
        graph.document_key = new_key.to_string();
        for node in &mut graph.nodes {
            if node.id == old_root_id {
                node.id = new_root_id.to_string();
            }
            for parent in &mut node.parents {
                if parent == old_root_id {
                    *parent = new_root_id.to_string();
                }
            }
            if let Some(rationale) = &mut node.rationale
                && rationale.source_id == old_root_id
            {
                rationale.source_id = new_root_id.to_string();
            }
        }
        graph.validate()?;
        self.graphs.insert(index, graph);
        Ok(())
    }
}

pub fn graph_path() -> Option<PathBuf> {
    config_dir().map(|dir| dir.join("document_graph.json"))
}

static GRAPH_LOCK: Mutex<()> = Mutex::new(());

fn graph_lock() -> MutexGuard<'static, ()> {
    GRAPH_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Load a store without silently replacing a damaged file. A parse/read
/// failure is returned and the original bytes remain at their path.
pub fn load_from(path: &Path) -> Result<DocumentGraphStore, String> {
    if !path.exists() {
        return Ok(DocumentGraphStore::default());
    }
    let content = std::fs::read_to_string(path)
        .map_err(|e| format!("Cannot read document graph {}: {e}", path.display()))?;
    let store = serde_json::from_str::<DocumentGraphStore>(&content)
        .map_err(|e| format!("Cannot parse document graph {}: {e}", path.display()))?;
    for graph in &store.graphs {
        graph
            .validate()
            .map_err(|e| format!("Invalid document graph {}: {e}", graph.document_key))?;
    }
    Ok(store)
}

/// Save atomically. The caller holds `GRAPH_LOCK` for read-modify-write
/// sequences through the public wrappers below.
pub fn save_to(path: &Path, store: &DocumentGraphStore) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("Cannot create graph directory: {e}"))?;
    }
    let json = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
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
        return Err(format!("Cannot save document graph: {error}"));
    }
    Ok(())
}

pub fn load() -> Result<DocumentGraphStore, String> {
    let path = graph_path().ok_or("No config dir resolvable")?;
    let _guard = graph_lock();
    load_from(&path)
}

pub fn save(store: &DocumentGraphStore) -> Result<(), String> {
    let path = graph_path().ok_or("No config dir resolvable")?;
    let _guard = graph_lock();
    save_to(&path, store)
}

/// Add a node in one locked load-modify-write transaction. The returned node
/// is not applied to an editor document; callers still make that choice.
pub fn add_node(
    document_key: &str,
    parent_ids: &[String],
    title: &str,
    content: &str,
    kind: DocumentNodeKind,
) -> Result<DocumentNode, String> {
    let path = graph_path().ok_or("No config dir resolvable")?;
    let _guard = graph_lock();
    let mut store = load_from(&path)?;
    let graph = store.graph_mut(document_key);
    let node = if kind == DocumentNodeKind::Synthesis {
        graph.synthesize(parent_ids, title, content)?
    } else if parent_ids.is_empty() {
        graph.create_node(title, content, kind, vec![])?
    } else if parent_ids.len() == 1 {
        if kind == DocumentNodeKind::Variant {
            graph.branch(&parent_ids[0], title, content)?
        } else {
            graph.revise(&parent_ids[0], title, content)?
        }
    } else {
        return Err("A revision or variant needs exactly one parent".to_string());
    };
    save_to(&path, &store)?;
    Ok(node)
}

/// Add a node with a caller-owned, stable identity. Unlike `create_node`,
/// this is idempotent: retrying the same editor event returns the existing
/// node instead of creating a duplicate branch. Parent ids use the same
/// stable identity space, which lets the editor persist lineage across
/// sessions without a second mapping table.
pub fn add_identified_node(
    document_key: &str,
    node_id: &str,
    parent_ids: &[String],
    title: &str,
    content: &str,
    kind: DocumentNodeKind,
) -> Result<DocumentNode, String> {
    add_identified_node_with_rationale(
        document_key,
        node_id,
        parent_ids,
        title,
        content,
        kind,
        None,
    )
}

/// Persist an identified node and its optional rationale in one locked
/// read-modify-write transaction. Existing callers keep the no-rationale
/// wrapper; revision writes use the explicit rationale variant.
pub fn add_identified_node_with_rationale(
    document_key: &str,
    node_id: &str,
    parent_ids: &[String],
    title: &str,
    content: &str,
    kind: DocumentNodeKind,
    rationale: Option<Rationale>,
) -> Result<DocumentNode, String> {
    let path = graph_path().ok_or("No config dir resolvable")?;
    let _guard = graph_lock();
    let mut store = load_from(&path)?;
    let node = store
        .graph_mut(document_key)
        .add_identified_with_rationale(node_id, parent_ids, title, content, kind, rationale)?;
    save_to(&path, &store)?;
    Ok(node)
}

/// Append a rollback while holding the graph lock. The target must still be
/// the current revision head and its original rationale must still describe
/// the same snapshots. The new node is the only mutation; the target and its
/// ancestors remain untouched.
pub fn append_rollback_node(
    document_key: &str,
    target_id: &str,
    node_id: &str,
    title: &str,
    content: &str,
    rationale: Rationale,
) -> Result<DocumentNode, String> {
    let path = graph_path().ok_or("No config dir resolvable")?;
    let _guard = graph_lock();
    let mut store = load_from(&path)?;
    if store.graph(document_key).is_none() {
        return Err("The document graph does not exist".to_string());
    }
    let node = store
        .graph_mut(document_key)
        .append_rollback(target_id, node_id, title, content, rationale)?;
    save_to(&path, &store)?;
    Ok(node)
}

/// Move a graph in one locked read-modify-write transaction. The caller keeps
/// the old and new root ids so Save As does not break parent references.
pub fn move_graph(
    old_key: &str,
    new_key: &str,
    old_root_id: &str,
    new_root_id: &str,
) -> Result<(), String> {
    let path = graph_path().ok_or("No config dir resolvable")?;
    let _guard = graph_lock();
    let mut store = load_from(&path)?;
    if old_key == new_key {
        return Ok(());
    }
    if store.graph(old_key).is_none() {
        if store.graph(new_key).is_some() {
            return Err(format!(
                "Cannot move a missing source graph onto the existing destination {new_key}"
            ));
        }
        return Ok(());
    }
    store.move_graph(old_key, new_key, old_root_id, new_root_id)?;
    save_to(&path, &store)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph() -> DocumentGraph {
        DocumentGraph::new("doc:notes.md")
    }

    fn ids(nodes: &[&DocumentNode]) -> Vec<String> {
        nodes.iter().map(|node| node.id.clone()).collect()
    }

    #[test]
    fn branching_preserves_the_parent_and_tracks_descendants() {
        let mut graph = graph();
        let root = graph.root("Root", "root text").unwrap();
        let branch = graph.branch(&root.id, "Branch", "branch text").unwrap();
        let revision = graph
            .revise(&branch.id, "Revision", "revision text")
            .unwrap();
        assert_eq!(graph.node(&root.id).unwrap().content, "root text");
        assert_eq!(
            graph.node(&branch.id).unwrap().parents,
            vec![root.id.clone()]
        );
        assert!(graph.descendants(&root.id).contains(&revision.id));
        assert!(graph.ancestors(&revision.id).contains(&root.id));
        assert_eq!(
            graph.path_to_root(&revision.id),
            Some(vec![
                root.id.clone(),
                branch.id.clone(),
                revision.id.clone()
            ])
        );
        assert_eq!(ids(&graph.children(&root.id)), vec![branch.id.clone()]);
    }

    #[test]
    fn latest_revision_ignores_alternative_variant_nodes() {
        let mut graph = graph();
        let root = graph.root("Root", "root").unwrap();
        let revision = graph.revise(&root.id, "Accepted", "accepted").unwrap();
        graph
            .branch(&revision.id, "Alternative", "alternative")
            .unwrap();
        assert_eq!(graph.latest_revision().unwrap().id, revision.id);
        let next = graph.revise(&revision.id, "Next", "next").unwrap();
        graph
            .synthesize(
                &[revision.id.clone(), root.id.clone()],
                "Synthesis",
                "synthesis",
            )
            .unwrap();
        assert_eq!(graph.latest_revision().unwrap().id, next.id);
    }

    #[test]
    fn move_graph_preserves_edges_and_never_overwrites_a_destination() {
        let mut graph = graph();
        let root = graph.root("Root", "root").unwrap();
        let revision = graph.revise(&root.id, "Accepted", "accepted").unwrap();
        let old_key = graph.document_key.clone();
        let new_key = "doc:renamed.md".to_string();
        let new_root_id = "document:doc:renamed.md:root".to_string();
        let mut store = DocumentGraphStore {
            graphs: vec![graph],
        };
        store
            .move_graph(&old_key, &new_key, &root.id, &new_root_id)
            .unwrap();
        let moved = store.graph(&new_key).unwrap();
        assert!(store.graph(&old_key).is_none());
        assert_eq!(moved.node(&new_root_id).unwrap().content, "root");
        assert_eq!(
            moved.node(&revision.id).unwrap().parents,
            vec![new_root_id.clone()]
        );
        store.graphs.push(DocumentGraph::new("doc:other.md"));
        assert!(
            store
                .move_graph("doc:other.md", &new_key, "other-root", &new_root_id)
                .is_err()
        );

        // A missing source must not silently adopt an existing destination's
        // graph. Save-As treats that as an identity conflict, not a successful
        // move, so the editor never renders or writes into the other document.
        let mut missing_source = DocumentGraphStore {
            graphs: vec![DocumentGraph::new(&new_key)],
        };
        assert!(
            missing_source
                .move_graph("doc:missing.md", &new_key, "missing-root", &new_root_id)
                .is_err()
        );
        assert!(missing_source.graph(&new_key).is_some());
        assert!(missing_source.graph("doc:missing.md").is_none());
    }

    #[test]
    fn synthesis_keeps_multiple_parents() {
        let mut graph = graph();
        for id in ["a", "b"] {
            graph
                .add_node(DocumentNode {
                    id: id.to_string(),
                    title: id.to_string(),
                    content: format!("{id} text"),
                    kind: DocumentNodeKind::Variant,
                    parents: vec![],
                    created_at: 1,
                    rationale: None,
                })
                .unwrap();
        }
        let synthesis = graph
            .synthesize(
                &["a".to_string(), "b".to_string()],
                "Combined",
                "combined text",
            )
            .unwrap();
        assert_eq!(synthesis.parents, vec!["a", "b"]);
        assert!(graph.ancestors(&synthesis.id).contains("a"));
        assert!(graph.ancestors(&synthesis.id).contains("b"));
        assert!(graph.synthesize(&["a".to_string()], "Bad", "Bad").is_err());
    }

    #[test]
    fn unknown_and_duplicate_parents_are_rejected() {
        let mut graph = graph();
        let error = graph.branch("missing", "Branch", "text").unwrap_err();
        assert!(error.contains("Unknown document parent"));
        graph
            .add_node(DocumentNode {
                id: "root".to_string(),
                title: "Root".to_string(),
                content: "root".to_string(),
                kind: DocumentNodeKind::Revision,
                parents: vec![],
                created_at: 1,
                rationale: None,
            })
            .unwrap();
        let duplicate = DocumentNode {
            id: "child".to_string(),
            title: "Child".to_string(),
            content: "child".to_string(),
            kind: DocumentNodeKind::Variant,
            parents: vec!["root".to_string(), "root".to_string()],
            created_at: 2,
            rationale: None,
        };
        assert!(graph.add_node(duplicate).is_err());
    }

    #[test]
    fn persisted_graphs_round_trip_and_reject_damage() {
        let dir = PathBuf::from("/tmp/opencode/re-gestalt-document-graph-roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("document_graph.json");
        let mut graph = graph();
        graph
            .add_node(DocumentNode {
                id: "root".to_string(),
                title: "Root".to_string(),
                content: "root".to_string(),
                kind: DocumentNodeKind::Revision,
                parents: vec![],
                created_at: 1,
                rationale: None,
            })
            .unwrap();
        graph.branch("root", "Branch", "branch").unwrap();
        let rationale = crate::rationale::Rationale::new(
            "proposal-1",
            crate::rationale::RationaleSource::Proposal,
            "Shorten the text",
            crate::rationale::RationaleDecision::Accepted,
            Vec::new(),
            "root",
            "accepted",
        );
        graph
            .add_identified_with_rationale(
                "revision-1",
                &["root".to_string()],
                "Accepted edit",
                "accepted",
                DocumentNodeKind::Revision,
                Some(rationale),
            )
            .unwrap();
        let store = DocumentGraphStore {
            graphs: vec![graph],
        };
        save_to(&path, &store).unwrap();
        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded, store);
        assert_eq!(
            loaded
                .graph("doc:notes.md")
                .unwrap()
                .node("revision-1")
                .unwrap()
                .rationale
                .as_ref()
                .unwrap()
                .source_id,
            "proposal-1"
        );
        let mut damaged = loaded.clone();
        damaged.graphs[0]
            .nodes
            .iter_mut()
            .find(|node| node.id == "revision-1")
            .unwrap()
            .rationale
            .as_mut()
            .unwrap()
            .after = "damaged".to_string();
        let damaged_json = serde_json::to_string_pretty(&damaged).unwrap();
        std::fs::write(&path, &damaged_json).unwrap();
        assert!(load_from(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), damaged_json);
        std::fs::write(&path, "not json").unwrap();
        assert!(load_from(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "not json");
    }

    #[test]
    fn rationale_after_snapshot_must_match_the_node() {
        let mut graph = graph();
        graph
            .add_node(DocumentNode {
                id: "root".to_string(),
                title: "Root".to_string(),
                content: "root".to_string(),
                kind: DocumentNodeKind::Revision,
                parents: vec![],
                created_at: 1,
                rationale: None,
            })
            .unwrap();
        let rationale = crate::rationale::Rationale::new(
            "proposal-1",
            crate::rationale::RationaleSource::Proposal,
            "Revise",
            crate::rationale::RationaleDecision::Accepted,
            Vec::new(),
            "root",
            "different",
        );
        let error = graph
            .add_identified_with_rationale(
                "revision-1",
                &["root".to_string()],
                "Accepted edit",
                "actual",
                DocumentNodeKind::Revision,
                Some(rationale),
            )
            .unwrap_err();
        assert!(error.contains("after snapshot"));
        assert_eq!(graph.nodes.len(), 1);
    }

    #[test]
    fn stable_ids_are_idempotent_and_keep_parent_lineage() {
        let mut graph = graph();
        let root = graph
            .add_identified(
                "document:root",
                &[],
                "Root",
                "root text",
                DocumentNodeKind::Revision,
            )
            .unwrap();
        let branch = graph
            .add_identified(
                "variant:one",
                std::slice::from_ref(&root.id),
                "Branch",
                "branch text",
                DocumentNodeKind::Variant,
            )
            .unwrap();
        let retry = graph
            .add_identified(
                "variant:one",
                &["different-parent".to_string()],
                "Changed title",
                "changed text",
                DocumentNodeKind::Revision,
            )
            .unwrap();
        assert_eq!(retry, branch);
        assert_eq!(graph.nodes.len(), 2);
        assert_eq!(graph.node("variant:one").unwrap().parents, vec![root.id]);
        assert!(
            graph
                .add_identified(
                    "bad",
                    &["missing".to_string()],
                    "Bad",
                    "bad",
                    DocumentNodeKind::Variant,
                )
                .is_err()
        );
    }

    #[test]
    fn validation_rejects_cycles_from_edited_files() {
        let mut graph = graph();
        for id in ["a", "b"] {
            graph
                .add_node(DocumentNode {
                    id: id.to_string(),
                    title: id.to_string(),
                    content: id.to_string(),
                    kind: DocumentNodeKind::Revision,
                    parents: vec![],
                    created_at: 1,
                    rationale: None,
                })
                .unwrap();
        }
        graph.nodes[0].parents = vec!["b".to_string()];
        graph.nodes[1].parents = vec!["a".to_string()];
        assert!(graph.validate().is_err());
    }
}
