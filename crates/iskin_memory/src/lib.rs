//! iskin_memory — fact database (L2).
//!
//! World model: in-RAM storage, JSON persistence on disk, temporal decay,
//! contradiction resolution, versioning ("as of date X"), entity graph,
//! consolidation (dream cycles).
//! Knows nothing about the LLM or goals — passive storage.

use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use iskin_types::traits::{EntityGraph, IskinError};
use iskin_types::{Entity, EntityId, Fact, FactId, Relation, Timestamp};

/* -------------------------------------------------------------------------- */
/*  Snapshot — JSON-friendly intermediate struct with string map keys          */
/* -------------------------------------------------------------------------- */

#[derive(Debug, Serialize, Deserialize)]
struct Snapshot {
    facts: HashMap<String, Fact>,
    entities: HashMap<String, Entity>,
    relations: Vec<Relation>,
    next_fact_id: u64,
    next_entity_id: u64,
}

impl Snapshot {
    fn from_world_model(world_model: &WorldModel) -> Self {
        let facts = world_model
            .facts
            .iter()
            .map(|(fact_id, fact)| (fact_id.0.to_string(), fact.clone()))
            .collect();
        let entities = world_model
            .entities
            .iter()
            .map(|(entity_id, entity)| (entity_id.0.to_string(), entity.clone()))
            .collect();
        Snapshot {
            facts,
            entities,
            relations: world_model.relations.clone(),
            next_fact_id: world_model.next_fact_id,
            next_entity_id: world_model.next_entity_id,
        }
    }

    /// Convert a snapshot into the in-memory world model, validating every
    /// invariant that the normal mutation paths enforce.
    fn into_world_model(self, path: PathBuf) -> Result<WorldModel, IskinError> {
        let mut facts = HashMap::new();
        let mut max_fact_id: Option<u64> = None;
        for (key, fact) in self.facts {
            let id_number = key.parse::<u64>().map_err(|error| {
                IskinError::Storage(format!(
                    "invalid FactId key in snapshot '{}': {}",
                    key, error
                ))
            })?;
            // P16: fact.id must match its map key.
            if fact.id.0 != id_number {
                return Err(IskinError::Storage(format!(
                    "snapshot fact id mismatch: key '{}' but fact has id {}",
                    key, fact.id.0
                )));
            }
            // P16: confidence must be in range.
            if !(0.0..=1.0).contains(&fact.confidence) {
                return Err(IskinError::Storage(format!(
                    "snapshot fact {} has out-of-range confidence {}",
                    id_number, fact.confidence
                )));
            }
            max_fact_id = Some(max_fact_id.map_or(id_number, |m| m.max(id_number)));
            facts.insert(FactId(id_number), fact);
        }
        let mut entities = HashMap::new();
        let mut max_entity_id: Option<u64> = None;
        for (key, entity) in self.entities {
            let id_number = key.parse::<u64>().map_err(|error| {
                IskinError::Storage(format!(
                    "invalid EntityId key in snapshot '{}': {}",
                    key, error
                ))
            })?;
            // P16: entity.id must match its map key.
            if entity.id.0 != id_number {
                return Err(IskinError::Storage(format!(
                    "snapshot entity id mismatch: key '{}' but entity has id {}",
                    key, entity.id.0
                )));
            }
            max_entity_id = Some(max_entity_id.map_or(id_number, |m| m.max(id_number)));
            entities.insert(EntityId(id_number), entity);
        }

        // P16: validate next-id counters are ahead of all existing ids.
        // Only check when the map is non-empty — an empty map with next_id=0
        // is valid (model created, nothing inserted yet).
        if let Some(max_id) = max_fact_id {
            if self.next_fact_id <= max_id {
                return Err(IskinError::Storage(format!(
                    "corrupted snapshot: next_fact_id {} but a fact with id {} exists",
                    self.next_fact_id, max_id
                )));
            }
        }
        if let Some(max_id) = max_entity_id {
            if self.next_entity_id <= max_id {
                return Err(IskinError::Storage(format!(
                    "corrupted snapshot: next_entity_id {} but an entity with id {} exists",
                    self.next_entity_id, max_id
                )));
            }
        }

        // P16: validate entity references in facts and relations.
        for fact in facts.values() {
            for entity_id in &fact.entities {
                if !entities.contains_key(entity_id) {
                    return Err(IskinError::Storage(format!(
                        "snapshot fact {} references nonexistent entity {:?}",
                        fact.id.0, entity_id
                    )));
                }
            }
        }
        for relation in &self.relations {
            if !entities.contains_key(&relation.from) {
                return Err(IskinError::Storage(format!(
                    "snapshot relation from {:?} references nonexistent entity",
                    relation.from
                )));
            }
            if !entities.contains_key(&relation.to) {
                return Err(IskinError::Storage(format!(
                    "snapshot relation to {:?} references nonexistent entity",
                    relation.to
                )));
            }
        }

        Ok(WorldModel {
            facts,
            entities,
            relations: self.relations,
            next_fact_id: self.next_fact_id,
            next_entity_id: self.next_entity_id,
            path,
        })
    }
}

/* -------------------------------------------------------------------------- */
/*  WorldModel                                                                */
/* -------------------------------------------------------------------------- */

/// In-memory world model with JSON persistence on disk.
///
/// Serialized format:
/// ```json
/// { "facts": { "0": Fact, "1": Fact, ... },
///   "entities": { "0": Entity, ... },
///   "relations": [Relation, ...],
///   "next_fact_id": N,
///   "next_entity_id": N }
/// ```
#[derive(Debug)]
pub struct WorldModel {
    facts: HashMap<FactId, Fact>,
    entities: HashMap<EntityId, Entity>,
    relations: Vec<Relation>,
    next_fact_id: u64,
    next_entity_id: u64,
    /// Path to the on-disk JSON snapshot.
    path: PathBuf,
}

/* -- Public API -- */

impl WorldModel {
    /// Load the world model from `path` if it exists, otherwise create an
    /// empty model. All mutations are persisted to this path atomically.
    ///
    /// For production use without explicit paths, see [`load_or_default`],
    /// which reads the memory file path from the global
    /// `iskin_config::paths()` (D5).
    ///
    /// Validates that the path has a file name component — a path ending in
    /// `..` or a bare directory would cause panics during atomic save later.
    pub fn load_or_create(path: impl AsRef<Path>) -> Result<Self, IskinError> {
        let path_buf = path.as_ref().to_path_buf();

        // P16: validate the path has a filename — temp_path() requires it.
        if path_buf.file_name().is_none() {
            return Err(IskinError::Storage(format!(
                "path has no file name: {}",
                path_buf.display()
            )));
        }

        match std::fs::read_to_string(&path_buf) {
            Ok(data) => {
                let snapshot: Snapshot = serde_json::from_str(&data).map_err(|error| {
                    IskinError::Storage(format!(
                        "failed to parse {}: {}",
                        path_buf.display(),
                        error
                    ))
                })?;
                snapshot.into_world_model(path_buf)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(WorldModel {
                facts: HashMap::new(),
                entities: HashMap::new(),
                relations: Vec::new(),
                next_fact_id: 0,
                next_entity_id: 0,
                path: path_buf,
            }),
            Err(error) => Err(IskinError::Storage(format!(
                "failed to read {}: {}",
                path_buf.display(),
                error
            ))),
        }
    }

    /// Production entry point. Reads the memory file path from the global
    /// `iskin_config::paths().data_dir` (D5). For tests, use
    /// `load_or_create(explicit_path)` — tests never require `init_paths`.
    ///
    /// # Panics
    ///
    /// Panics if [`iskin_config::init_paths`] has not been called yet.
    pub fn load_or_default() -> Result<Self, IskinError> {
        let path = iskin_config::storage_path()
            .join("memory")
            .join("memory.json");
        Self::load_or_create(path)
    }

    /// Create a new entity and return its id.
    pub fn add_entity(&mut self, name: &str, kind: &str) -> Result<EntityId, IskinError> {
        let id = EntityId(self.next_entity_id);
        self.next_entity_id += 1;
        let entity = Entity {
            id,
            name: name.to_string(),
            kind: kind.to_string(),
        };
        self.entities.insert(id, entity);
        self.save()?;
        Ok(id)
    }

    /// Add a directed relation between two entities.
    ///
    /// Returns an error if either entity does not exist in the world model.
    pub fn add_relation(
        &mut self,
        from: EntityId,
        kind: &str,
        to: EntityId,
    ) -> Result<(), IskinError> {
        if !self.entities.contains_key(&from) {
            return Err(IskinError::Storage(format!(
                "add_relation: source entity {:?} does not exist",
                from
            )));
        }
        if !self.entities.contains_key(&to) {
            return Err(IskinError::Storage(format!(
                "add_relation: target entity {:?} does not exist",
                to
            )));
        }

        self.relations.push(Relation {
            from,
            kind: kind.to_string(),
            to,
        });
        self.save()?;
        Ok(())
    }

    /// Return all facts whose `valid_until` is in the past — expired
    /// facts hidden from normal selection. Tool-only retrieval path.
    pub fn get_expired_facts(&self, now: Timestamp) -> Vec<&Fact> {
        let mut expired: Vec<&Fact> = self
            .facts
            .values()
            .filter(|fact| fact.is_expired_at(now))
            .collect();
        expired.sort_by_key(|fact| fact.id.0);
        expired
    }

    /// Return all facts that reference the given entity.
    pub fn facts_by_entity(&self, id: EntityId) -> Vec<&Fact> {
        self.facts
            .values()
            .filter(|fact| fact.entities.contains(&id))
            .collect()
    }

    /* -- internal -- */

    /// Persist the current state to disk atomically:
    ///   1. Serialize to JSON.
    ///   2. Write to a temporary file (`.json.tmp` extension), keeping the
    ///      handle open to avoid a reopen race.
    ///   3. Fsync the temp file.
    ///   4. Atomically rename over the real path.
    ///   5. Fsync the parent directory to durably record the rename.
    fn save(&self) -> Result<(), IskinError> {
        let snapshot = Snapshot::from_world_model(self);
        let json = serde_json::to_string_pretty(&snapshot)
            .map_err(|error| IskinError::Storage(format!("serialization failed: {}", error)))?;

        let temp_path = self.temp_path();
        let file = std::fs::File::create(&temp_path).map_err(|error| {
            IskinError::Storage(format!(
                "failed to create {}: {}",
                temp_path.display(),
                error
            ))
        })?;
        {
            use std::io::Write;
            let mut writer = &file;
            writer.write_all(json.as_bytes()).map_err(|error| {
                IskinError::Storage(format!(
                    "failed to write {}: {}",
                    temp_path.display(),
                    error
                ))
            })?;
            writer.flush().map_err(|error| {
                IskinError::Storage(format!(
                    "failed to flush {}: {}",
                    temp_path.display(),
                    error
                ))
            })?;
        }
        // fsync temp file using the already-open handle — no reopen race.
        file.sync_all().map_err(|error| {
            IskinError::Storage(format!(
                "failed to fsync {}: {}",
                temp_path.display(),
                error
            ))
        })?;

        std::fs::rename(&temp_path, &self.path).map_err(|error| {
            IskinError::Storage(format!(
                "failed to rename {} -> {}: {}",
                temp_path.display(),
                self.path.display(),
                error
            ))
        })?;

        // fsync parent directory AFTER rename to durably record it.
        if let Some(parent) = self.path.parent() {
            if let Ok(dir) = std::fs::File::open(parent) {
                dir.sync_all().map_err(|error| {
                    IskinError::Storage(format!(
                        "failed to fsync directory {}: {}",
                        parent.display(),
                        error
                    ))
                })?;
            }
        }

        Ok(())
    }

    fn temp_path(&self) -> PathBuf {
        // file_name() is guaranteed Some by the validation in load_or_create.
        let mut temp_file_name = self.path.file_name().unwrap().to_os_string();
        temp_file_name.push(".tmp");
        self.path.with_file_name(temp_file_name)
    }
}

/* -------------------------------------------------------------------------- */
/*  Trait impls                                                               */
/* -------------------------------------------------------------------------- */

// M4.1: FactStore trait removed — these are now inherent methods.
#[allow(dead_code)]
impl WorldModel {
    fn insert(&mut self, fact: Fact) -> Result<FactId, IskinError> {
        // P25: facts without entity bindings are invisible to the selector.
        if fact.entities.is_empty() {
            return Err(IskinError::Storage(
                "fact must have at least one entity".to_string(),
            ));
        }
        // P16: validate confidence range
        if !(0.0..=1.0).contains(&fact.confidence) {
            return Err(IskinError::Storage(format!(
                "fact confidence {} is out of range [0.0, 1.0]",
                fact.confidence
            )));
        }
        // P16: validate referenced entities exist
        for entity_id in &fact.entities {
            if !self.entities.contains_key(entity_id) {
                return Err(IskinError::Storage(format!(
                    "fact references entity {:?} which does not exist",
                    entity_id
                )));
            }
        }

        let id = FactId(self.next_fact_id);
        self.next_fact_id += 1;
        let mut fact = fact;
        fact.id = id;
        self.facts.insert(id, fact);
        self.save()?;
        Ok(id)
    }

    fn get(&self, id: FactId) -> Result<Option<Fact>, IskinError> {
        Ok(self.facts.get(&id).cloned())
    }

    fn all(&self) -> Result<Vec<Fact>, IskinError> {
        let mut all_facts: Vec<Fact> = self.facts.values().cloned().collect();
        // Deterministic order: HashMap iteration order is random.
        all_facts.sort_by_key(|fact| fact.id.0);
        Ok(all_facts)
    }

    fn touch(&mut self, id: FactId) -> Result<(), IskinError> {
        if let Some(fact) = self.facts.get_mut(&id) {
            fact.access_count = fact.access_count.saturating_add(1);
            self.save()?;
        }
        Ok(())
    }
}

impl EntityGraph for WorldModel {
    fn related(&self, id: EntityId, relation: &str) -> Result<Vec<EntityId>, IskinError> {
        Ok(self
            .relations
            .iter()
            .filter(|relation_entry| relation_entry.from == id && relation_entry.kind == relation)
            .map(|relation_entry| relation_entry.to)
            .collect())
    }

    fn neighbors(&self, id: EntityId) -> Result<Vec<EntityId>, IskinError> {
        let mut neighbor_ids: Vec<EntityId> = self
            .relations
            .iter()
            .filter_map(|relation_entry| {
                if relation_entry.from == id {
                    Some(relation_entry.to)
                } else if relation_entry.to == id {
                    Some(relation_entry.from)
                } else {
                    None
                }
            })
            .collect();
        neighbor_ids.sort_by_key(|entity_id| entity_id.0);
        neighbor_ids.dedup();
        Ok(neighbor_ids)
    }
}

/* -------------------------------------------------------------------------- */
/*  Tests                                                                     */
/* -------------------------------------------------------------------------- */

#[cfg(test)]
mod tests {
    use super::*;
    use iskin_types::traits::EntityGraph;
    use iskin_types::{FactKind, FactSource};

    /// Helper: create a temporary directory that is cleaned up on drop.
    static TMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    struct TmpDir {
        path: PathBuf,
    }
    impl TmpDir {
        fn new() -> Self {
            let count = TMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "iskin_memory_test_{}_{}",
                std::process::id(),
                count
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TmpDir { path: dir }
        }
        fn join(&self, name: &str) -> PathBuf {
            self.path.join(name)
        }
    }
    impl Drop for TmpDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sample_fact(entities: Vec<EntityId>) -> Fact {
        Fact {
            id: FactId(999), // overwritten by insert() regardless
            kind: FactKind::World,
            source: FactSource::EnvObserved,
            entities,
            statement: "sample fact".into(),
            confidence: 1.0,
            valid_from: None,
            valid_until: None,
            recorded_at: 42,
            access_count: 0,
        }
    }

    #[test]
    fn load_or_create_empty_model() {
        let tmp = TmpDir::new();
        let world_model = WorldModel::load_or_create(tmp.join("empty.json")).unwrap();
        assert_eq!(world_model.facts.len(), 0);
        assert_eq!(world_model.entities.len(), 0);
        assert!(world_model.relations.is_empty());
    }

    #[test]
    fn add_entity_returns_incrementing_ids() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("entities.json")).unwrap();
        let first_entity_id = world_model.add_entity("user:nikita", "person").unwrap();
        let second_entity_id = world_model.add_entity("host:devbox", "host").unwrap();
        assert_eq!(first_entity_id, EntityId(0));
        assert_eq!(second_entity_id, EntityId(1));
    }

    #[test]
    fn insert_and_get_fact() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("facts.json")).unwrap();
        let entity = world_model.add_entity("host:devbox", "host").unwrap();
        let fact_id = world_model.insert(sample_fact(vec![entity])).unwrap();
        assert_eq!(fact_id, FactId(0));

        let got = world_model.get(fact_id).unwrap().unwrap();
        assert_eq!(got.id, FactId(0));
        assert_eq!(got.statement, "sample fact");
    }

    #[test]
    fn insert_rejects_nonexistent_entity() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("invalid_entity.json")).unwrap();
        let nonexistent = EntityId(999);
        let result = world_model.insert(sample_fact(vec![nonexistent]));
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("does not exist"));
    }

    #[test]
    fn insert_rejects_empty_entities() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("empty_entities.json")).unwrap();
        let result = world_model.insert(sample_fact(vec![]));
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("at least one entity"));
    }

    #[test]
    fn insert_rejects_out_of_range_confidence() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("bad_confidence.json")).unwrap();
        let entity = world_model.add_entity("host:box", "host").unwrap();
        let mut fact = sample_fact(vec![entity]);
        fact.confidence = 1.5;
        let result = world_model.insert(fact);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("confidence"));
    }

    #[test]
    fn add_relation_and_query() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("relations.json")).unwrap();
        let user = world_model.add_entity("user:nikita", "person").unwrap();
        let host = world_model.add_entity("host:devbox", "host").unwrap();

        world_model.add_relation(user, "owns", host).unwrap();

        let related = world_model.related(user, "owns").unwrap();
        assert_eq!(related, vec![host]);

        // Wrong relation kind returns empty.
        let unrelated = world_model.related(user, "depends_on").unwrap();
        assert!(unrelated.is_empty());
    }

    #[test]
    fn add_relation_rejects_nonexistent_entities() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("bad_relation.json")).unwrap();
        let real = world_model.add_entity("user:nikita", "person").unwrap();
        let ghost = EntityId(999);
        // Non-existent source.
        assert!(world_model.add_relation(ghost, "owns", real).is_err());
        // Non-existent target.
        assert!(world_model.add_relation(real, "owns", ghost).is_err());
    }

    #[test]
    fn facts_by_entity_filters_correctly() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("filter.json")).unwrap();
        let entity1 = world_model.add_entity("host:devbox", "host").unwrap();
        let entity2 = world_model.add_entity("user:nikita", "person").unwrap();

        world_model.insert(sample_fact(vec![entity1])).unwrap();
        world_model
            .insert(Fact {
                entities: vec![entity1, entity2],
                ..sample_fact(vec![entity1]) // vec passed as required entities, just needs 1
            })
            .unwrap();

        let for_entity1 = world_model.facts_by_entity(entity1);
        assert_eq!(for_entity1.len(), 2);

        let for_entity2 = world_model.facts_by_entity(entity2);
        assert_eq!(for_entity2.len(), 1);
    }

    #[test]
    fn facts_by_entity_empty() {
        let tmp = TmpDir::new();
        let world_model = WorldModel::load_or_create(tmp.join("no_facts.json")).unwrap();
        let entity = EntityId(0); // entity doesn't exist, but the method filters facts, not entities
        let result = world_model.facts_by_entity(entity);
        assert!(result.is_empty());
    }

    #[test]
    fn get_missing_fact_returns_none() {
        let tmp = TmpDir::new();
        let world_model = WorldModel::load_or_create(tmp.join("nofact.json")).unwrap();
        let result = world_model.get(FactId(42)).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn persistence_round_trip() {
        let tmp = TmpDir::new();
        let path = tmp.join("roundtrip.json");

        // Write.
        {
            let mut world_model = WorldModel::load_or_create(&path).unwrap();
            let entity = world_model.add_entity("host:box", "host").unwrap();
            world_model.add_relation(entity, "runs_on", entity).unwrap();
            world_model.insert(sample_fact(vec![entity])).unwrap();
        }

        // Read back.
        let world_model = WorldModel::load_or_create(&path).unwrap();
        assert_eq!(world_model.entities.len(), 1);
        assert_eq!(world_model.facts.len(), 1);
        assert_eq!(world_model.relations.len(), 1);
        assert_eq!(world_model.next_entity_id, 1);
        assert_eq!(world_model.next_fact_id, 1);
    }

    #[test]
    fn entity_only_round_trip() {
        let tmp = TmpDir::new();
        let path = tmp.join("entity_only.json");

        {
            let mut world_model = WorldModel::load_or_create(&path).unwrap();
            world_model.add_entity("host:box", "host").unwrap();
            world_model.add_entity("user:nikita", "person").unwrap();
        }

        let world_model = WorldModel::load_or_create(&path).unwrap();
        assert_eq!(world_model.entities.len(), 2);
        assert_eq!(world_model.facts.len(), 0);
        assert_eq!(world_model.next_entity_id, 2);
        assert_eq!(world_model.next_fact_id, 0);
    }

    #[test]
    fn loading_nonexistent_file_creates_empty_model() {
        let tmp = TmpDir::new();
        let world_model = WorldModel::load_or_create(tmp.join("no_such_file.json")).unwrap();
        assert!(world_model.facts.is_empty());
        assert!(world_model.entities.is_empty());
        assert!(world_model.relations.is_empty());
    }

    #[test]
    fn corrupted_snapshot_next_id_behind_existing_id() {
        let tmp = TmpDir::new();
        let path = tmp.join("corrupt_next_id.json");
        // Hand-craft a snapshot where next_fact_id is behind an existing key.
        let bad_json = r#"{"facts":{"5":{"id":5,"kind":"World","source":"EnvObserved","entities":[0],"statement":"bad","confidence":1.0,"valid_from":null,"valid_until":null,"recorded_at":0}},"entities":{"0":{"id":0,"name":"x","kind":"t"}},"relations":[],"next_fact_id":0,"next_entity_id":1}"#;
        std::fs::write(&path, bad_json).unwrap();
        let result = WorldModel::load_or_create(&path);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("corrupted snapshot"));
    }

    #[test]
    fn corrupted_json_is_rejected() {
        let tmp = TmpDir::new();
        let path = tmp.join("bad.json");
        std::fs::write(&path, "this is not json at all {{{").unwrap();
        let result = WorldModel::load_or_create(&path);
        assert!(result.is_err());
    }

    #[test]
    fn insert_validates_confidence_range_bounds() {
        let tmp = TmpDir::new();
        let mut world_model = WorldModel::load_or_create(tmp.join("conf_bounds.json")).unwrap();
        let entity = world_model.add_entity("e", "test").unwrap();

        // 0.0 and 1.0 are valid
        let mut fact = sample_fact(vec![entity]);

        fact.confidence = 0.0;
        assert!(world_model.insert(fact.clone()).is_ok());

        fact.confidence = 1.0;
        assert!(world_model.insert(fact.clone()).is_ok());

        // Negative is invalid
        fact.confidence = -0.1;
        assert!(world_model.insert(fact.clone()).is_err());

        // Above 1.0 is invalid
        fact.confidence = 1.0001;
        assert!(world_model.insert(fact).is_err());
    }

    #[test]
    fn path_without_filename_is_rejected() {
        let result = WorldModel::load_or_create("/"); // directory, no file name
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("file name"));
    }

    #[test]
    fn snapshot_fact_id_mismatch_is_rejected() {
        let tmp = TmpDir::new();
        let path = tmp.join("mismatch.json");
        // key "0" but fact.id == 5
        let bad_json = r#"{"facts":{"0":{"id":5,"kind":"World","source":"EnvObserved","entities":[],"statement":"bad","confidence":1.0,"valid_from":null,"valid_until":null,"recorded_at":0}},"entities":{},"relations":[],"next_fact_id":1,"next_entity_id":0}"#;
        std::fs::write(&path, bad_json).unwrap();
        let result = WorldModel::load_or_create(&path);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("id mismatch"));
    }

    #[test]
    fn snapshot_fact_references_nonexistent_entity() {
        let tmp = TmpDir::new();
        let path = tmp.join("bad_ref.json");
        // fact references entity 999 that doesn't exist
        let bad_json = r#"{"facts":{"0":{"id":0,"kind":"World","source":"EnvObserved","entities":[999],"statement":"bad","confidence":1.0,"valid_from":null,"valid_until":null,"recorded_at":0}},"entities":{},"relations":[],"next_fact_id":1,"next_entity_id":0}"#;
        std::fs::write(&path, bad_json).unwrap();
        let result = WorldModel::load_or_create(&path);
        assert!(result.is_err());
        let error_message = result.unwrap_err().to_string();
        assert!(error_message.contains("nonexistent entity"));
    }
}
