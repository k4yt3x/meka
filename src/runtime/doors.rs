//! The doors a host reaches memories and skills through, so it names neither store. Each operation
//! is the function below the runtime that today's doors call, and a write is the one every door of
//! its store converges on: [`MemoryStore::put`], [`SkillCache::write`] and [`SkillCache::delete`].

use std::sync::Arc;

use meka_base::{
    error::{MekaError, Result},
    memory::{ImportedMemory, Memory},
    skills::{DeletedSkill, SavedSkill, Skill, SkillCache, SkillIndex, SkillWrite},
};
use meka_store::memory::{BodyWrite, MemoryFilter, MemoryStore, MemoryView, MemoryWrite};

use super::assembly::Assembly;

/// The memories a process keeps, as the shell, HTTP and the screen read and write them.
#[derive(Clone)]
pub(crate) struct Memories {
    store: Arc<MemoryStore>,
}

/// A memory a search found, as the index lists it now, with the words of it the search was found
/// on.
#[derive(Debug, Clone)]
pub(crate) struct FoundMemory {
    pub(crate) memory: Memory,
    pub(crate) excerpt: String,
}

/// One memory with its body, and the memories whose references name it.
#[derive(Debug, Clone)]
pub(crate) struct ShownMemory {
    pub(crate) memory: Memory,
    pub(crate) referenced_by: Vec<String>,
}

impl Memories {
    /// The memories every session of `assembly` keeps. The store reads and writes whatever
    /// `[memory].enabled` says, since that switch decides whether an agent keeps memories and not
    /// whether the operator reaches what is stored.
    pub(crate) fn new(assembly: &Assembly) -> Self {
        Self {
            store: Arc::clone(&assembly.memories),
        }
    }

    /// The memories `filter` selects, in index order and without their bodies.
    pub(crate) async fn list(&self, filter: &MemoryFilter) -> Result<Vec<Memory>> {
        self.store.list(filter).await.map_err(as_refusal)
    }

    /// The memories a search for `words` finds within `filter`, best first and at most `limit`:
    /// the ladder the agent's `memory_search` climbs, so an operator and the model find the same
    /// memories for the same words. Each is read again from its own tier, and one deleted since the
    /// search is left out rather than invented. Words with nothing searchable in them find nothing.
    pub(crate) async fn search(
        &self,
        words: &str,
        filter: &MemoryFilter,
        limit: usize,
    ) -> Result<Vec<FoundMemory>> {
        let found = self
            .store
            .find(&[words.to_string()], filter, limit)
            .await
            .map_err(as_refusal)?;
        let mut listed = Vec::new();
        for hit in found.map(|found| found.results.hits).unwrap_or_default() {
            let view = MemoryView::for_operator(Some(&hit.project));
            if let Some(memory) = self.store.get(&hit.name, &view).await.map_err(as_refusal)? {
                listed.push(FoundMemory {
                    memory,
                    excerpt: hit.excerpt,
                });
            }
        }
        Ok(listed)
    }

    /// One memory within `view`, body included, with the names of the memories that cite it. An
    /// operator reading a memory is not the agent recalling it, so no read is recorded.
    pub(crate) async fn show(&self, name: &str, view: &MemoryView) -> Result<ShownMemory> {
        let memory = self
            .store
            .get(name, view)
            .await
            .map_err(as_refusal)?
            .ok_or_else(|| MekaError::MemoryNotFound {
                name: name.to_string(),
            })?;
        let referenced_by = self
            .store
            .referenced_by(&memory.name, &MemoryView::citing(&memory.project))
            .await
            .map_err(as_refusal)?
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        Ok(ShownMemory {
            memory,
            referenced_by,
        })
    }

    /// Create or update one memory: [`MemoryStore::put`], every door's rules in one transaction.
    pub(crate) async fn write(&self, write: MemoryWrite) -> Result<Memory> {
        self.store.put(write).await
    }

    /// Replace one memory's body with `body` while it still reads `expected`, as an editor saving
    /// what it was handed: whether it was saved, the memory is gone, or its body moved meanwhile.
    pub(crate) async fn write_body(
        &self,
        name: &str,
        view: &MemoryView,
        expected: &str,
        body: String,
        verified: bool,
    ) -> Result<BodyWrite> {
        meka_base::memory::validate_memory_lookup(name).map_err(MekaError::Usage)?;
        self.store
            .write_body(name, view, expected, body, verified)
            .await
            .map_err(as_refusal)
    }

    /// Delete one memory within `view` and answer it as it was. A name the lookup rule refuses is
    /// refused rather than looked for, and one no memory has is
    /// [`MekaError::MemoryNotFound`], from the statement's own answer.
    pub(crate) async fn delete(&self, name: &str, view: &MemoryView) -> Result<Memory> {
        meka_base::memory::validate_memory_lookup(name).map_err(MekaError::Usage)?;
        self.store
            .delete(name, view)
            .await
            .map_err(as_refusal)?
            .ok_or_else(|| MekaError::MemoryNotFound {
                name: name.to_string(),
            })
    }

    /// Every memory within `view`, bodies included, for an export.
    pub(crate) async fn export(&self, view: &MemoryView) -> Result<Vec<Memory>> {
        self.store.export_all(view).await.map_err(as_refusal)
    }

    /// Write every memory of an export, all or none; `force` overwrites a name its tier holds.
    /// Answers how many were written.
    pub(crate) async fn import(&self, entries: Vec<ImportedMemory>, force: bool) -> Result<usize> {
        self.store.import(entries, force).await
    }

    /// Check that the search index holds every stored memory, rebuilding it first when `rebuild`
    /// asks: a rebuild that still leaves the two disagreeing is worth hearing about.
    pub(crate) async fn verify(&self, rebuild: bool) -> Result<()> {
        if rebuild {
            self.store.rebuild_index().await?;
        }
        self.store.integrity_check().await
    }
}

/// A refusal of the memory store's own, as a door says it: [`MekaError::InvalidRequest`] is a
/// provider rejecting a body, and the store's reasons (a name in several tiers, the inline budget)
/// are the caller's to act on.
fn as_refusal(error: MekaError) -> MekaError {
    match error {
        MekaError::InvalidRequest(refusal) => MekaError::Usage(refusal),
        error => error,
    }
}

/// The skills a process reads, as the shell, HTTP, ACP and the screen list, show and write them.
#[derive(Clone)]
pub(crate) struct Skills {
    cache: Arc<SkillCache>,
}

/// One skill and its body as stored, frontmatter stripped and nothing added.
#[derive(Debug, Clone)]
pub(crate) struct SourcedSkill {
    pub(crate) skill: Skill,
    pub(crate) text: String,
}

impl Skills {
    /// The skills every session of `assembly` reads, through the same cache, so a write here is
    /// what their next read sees. When `[skills].enabled` is off, a cache of the door's own over
    /// the same roots: that switch decides whether an agent sees skills, not whether the operator's
    /// doors reach the store.
    pub(crate) fn new(assembly: &Assembly) -> Self {
        let cache = if assembly.skills.enabled() {
            Arc::clone(&assembly.skills)
        } else {
            SkillCache::discover(
                &assembly.config.directories,
                assembly.config.skills_additional_directories.clone(),
            )
        };
        Self { cache }
    }

    /// Every skill the roots hold, and the directories that failed to load with why.
    pub(crate) async fn list(&self) -> Arc<SkillIndex> {
        self.cache.current().await
    }

    /// One skill and its body as stored, which an editing client reads and writes back unchanged:
    /// the agent's copy carries a header that a write would bake into the file.
    pub(crate) async fn source(&self, name: &str) -> Result<SourcedSkill> {
        let skill = self.find(name).await?;
        let text = meka_base::skills::load_skill_source(&skill)
            .await
            .map_err(MekaError::io)?;
        Ok(SourcedSkill { skill, text })
    }

    /// One skill's body as the agent receives it: the base-directory header, then the body.
    pub(crate) async fn body(&self, name: &str) -> Result<String> {
        let skill = self.find(name).await?;
        meka_base::skills::load_skill_body(&skill, self.cache.root())
            .await
            .map_err(MekaError::io)
    }

    /// Write one skill into Meka's own root: [`SkillCache::write`].
    pub(crate) async fn write(&self, write: SkillWrite) -> Result<SavedSkill> {
        self.cache.write(write).await
    }

    /// Delete one skill from Meka's own root: [`SkillCache::delete`].
    pub(crate) async fn delete(&self, name: &str) -> Result<DeletedSkill> {
        self.cache.delete(name).await
    }

    /// The skill `name` resolves to, or why none does: one that failed to load says so, in the
    /// one phrasing every reader of a skill uses, and one with no directory is
    /// [`MekaError::SkillNotFound`].
    async fn find(&self, name: &str) -> Result<Skill> {
        let installed = self.cache.current().await;
        if let Some(skill) = installed.find(name) {
            return Ok(skill.clone());
        }
        Err(match installed.skip_reason(name) {
            Some(_) => MekaError::Usage(installed.unavailable(name)),
            None => MekaError::SkillNotFound {
                name: name.to_string(),
            },
        })
    }
}

#[cfg(test)]
mod tests;
