//! The command palette model: fuzzy search over the registry, ranked
//! by fuzzy score plus recency and frequency of use.
//!
//! [`CommandPalette`] borrows a [`CommandRegistry`] (the single source
//! of truth for command ids, titles and categories) and adds the only
//! state the palette itself owns: per-command usage history. The shell
//! calls [`CommandPalette::record_use`] every time a command fires —
//! from the palette or from a keybinding — and renders
//! [`CommandPalette::query`] results. History round-trips through
//! [`UsageRecord`]s ([`CommandPalette::export_history`] /
//! [`CommandPalette::import_history`]) so recency survives relaunches.
//!
//! ```
//! use kestrel_commands::{CommandPalette, CommandRegistry, PaletteConfig};
//!
//! let registry = CommandRegistry::with_defaults();
//! let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
//! palette.record_use_at(&kestrel_commands::CommandId::new("tasks.run"), 1_000);
//! let hits = palette.query_at("toggle term", 5, 2_000);
//! assert_eq!(hits[0].command.id.as_str(), "workbench.toggleTerminal");
//! ```
//!
//! # Matching
//!
//! The query is trimmed, then matched with the shared fuzzy matcher
//! (`kestrel-search`, smart-case subsequence with word-boundary and
//! camelCase bonuses — the same matcher the file finder uses) against
//! four fields of each command, in priority order: title, id,
//! category, description. A command's fuzzy score is the best field
//! score (earlier fields win ties) and [`PaletteHit::indices`] are the
//! matched character indices into that winning field
//! ([`PaletteHit::matched_field`]); the shell highlights the title
//! when the winning field is the title. A non-empty query returns
//! only matches; an empty query returns every command, which is the
//! most-recently-used list.
//!
//! # Ranking
//!
//! `score = fuzzy_score + boost`, where the boost is a recency bonus
//! decaying exponentially with the age of the last use (half-life and
//! maximum in [`PaletteConfig`]) plus a capped frequency bonus per
//! recorded use. Boosts are sized in fuzzy-score units (a matched
//! character is worth ~16 points) so a recently used command with a
//! slightly worse alignment can overtake a stale one without hiding a
//! much better alignment. Ordering is total and deterministic:
//! score descending, then last-used time descending, then use
//! sequence descending, then use count descending, then title, then
//! id.
//!
//! Query cost is O(commands × fields) fuzzy matches — trivial for a
//! registry, and the `commands/palette_query` bench guards it.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use kestrel_search::fuzzy_match;
use serde::{Deserialize, Serialize};

use crate::registry::{Command, CommandId, CommandRegistry};

/// Ranking tuning for a [`CommandPalette`].
///
/// Scores are in the fuzzy matcher's units (see the module docs), so
/// the defaults let recency reorder close alignments without ever
/// hiding a much better one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteConfig {
    /// Maximum recency bonus, reached by a just-used command and
    /// decaying exponentially (see `recency_half_life_ms`). Set to 0
    /// to disable the recency boost.
    pub recency_boost: i32,
    /// Age at which the recency bonus halves, in milliseconds. The
    /// default is 7 days — commands are reused over a project, not a
    /// session. Zero is treated as 1 ms (effectively immediate
    /// decay); set `recency_boost` to 0 to disable instead.
    pub recency_half_life_ms: u64,
    /// Flat bonus per recorded use, before the cap.
    pub frequency_per_use: i32,
    /// Maximum total frequency bonus. Set `frequency_per_use` to 0 to
    /// disable the frequency boost.
    pub max_frequency_boost: i32,
}

impl Default for PaletteConfig {
    fn default() -> Self {
        Self {
            recency_boost: 24,
            recency_half_life_ms: 7 * 24 * 60 * 60 * 1000,
            frequency_per_use: 2,
            max_frequency_boost: 20,
        }
    }
}

/// Which command field a palette hit matched (see the module docs).
/// Priority order for ties: `Title`, `Id`, `Category`, `Description`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MatchedField {
    /// The command's human-readable title.
    Title,
    /// The stable command id, e.g. `workbench.toggleTerminal`.
    Id,
    /// The palette category, e.g. `editor`.
    Category,
    /// The optional longer description.
    Description,
}

/// Recorded usage of one command: how often it fired and when it last
/// fired. Created and updated by [`CommandPalette::record_use`]; the
/// shell reads it through [`CommandPalette::usage`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PaletteUsage {
    use_count: u64,
    last_used_ms: Option<u64>,
    seq: u64,
}

impl PaletteUsage {
    /// How many times the command was recorded as fired.
    pub fn use_count(&self) -> u64 {
        self.use_count
    }

    /// Milliseconds since the Unix epoch of the last recorded use.
    pub fn last_used_ms(&self) -> Option<u64> {
        self.last_used_ms
    }
}

/// One command's usage history in persistable form, as produced by
/// [`CommandPalette::export_history`] and consumed by
/// [`CommandPalette::import_history`]. Serialize with serde_json (or
/// store field by field); the use sequence is not persisted —
/// `import_history` re-stamps it in record order, so an exported
/// history replays in exactly the same ranking order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// The command id the record belongs to.
    pub id: String,
    /// How many times the command fired.
    pub use_count: u64,
    /// Milliseconds since the Unix epoch of the last recorded use.
    pub last_used_ms: Option<u64>,
}

/// One palette query result: the matched command and everything the
/// shell needs to render and rank it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaletteHit<'a> {
    /// The matched command (borrowed from the registry).
    pub command: &'a Command,
    /// Combined ranking score, `fuzzy_score + boost` (saturating).
    /// Higher is better; hits are sorted by it (see the module docs
    /// for the full ordering).
    pub score: i32,
    /// The fuzzy alignment score alone, against `matched_field`.
    pub fuzzy_score: i32,
    /// The recency + frequency boost added to `fuzzy_score`.
    pub boost: i32,
    /// The field the query matched best.
    pub matched_field: MatchedField,
    /// Character indices into the matched field's text of the matched
    /// query characters, for highlighting. Empty for an empty query.
    pub indices: Vec<u32>,
    /// How many times the command was recorded as fired.
    pub use_count: u64,
    /// Milliseconds since the Unix epoch of the last recorded use.
    pub last_used_ms: Option<u64>,
}

/// The command palette over a borrowed [`CommandRegistry`]: usage
/// history plus ranked fuzzy queries. See the module docs for the
/// matching and ranking contracts.
#[derive(Debug, Clone)]
pub struct CommandPalette<'a> {
    registry: &'a CommandRegistry,
    config: PaletteConfig,
    usage: HashMap<CommandId, PaletteUsage>,
    next_seq: u64,
}

impl<'a> CommandPalette<'a> {
    /// A palette over `registry` ranking with `config`.
    pub fn from_registry(registry: &'a CommandRegistry, config: PaletteConfig) -> Self {
        Self {
            registry,
            config,
            usage: HashMap::new(),
            next_seq: 1,
        }
    }

    /// The ranking configuration.
    pub fn config(&self) -> &PaletteConfig {
        &self.config
    }

    /// Number of commands in the underlying registry.
    pub fn command_count(&self) -> usize {
        self.registry.len()
    }

    /// Number of commands with recorded usage history.
    pub fn history_len(&self) -> usize {
        self.usage.len()
    }

    /// Whether the command has recorded usage history.
    pub fn contains(&self, id: &CommandId) -> bool {
        self.usage.contains_key(id)
    }

    /// The recorded usage of `id`, when it ever fired.
    pub fn usage(&self, id: &CommandId) -> Option<&PaletteUsage> {
        self.usage.get(id)
    }

    /// Records a firing of `id` at the current time: use count
    /// increments and the command becomes most-recently-used. Returns
    /// `false` (recording nothing) when `id` is not in the registry —
    /// executed commands always are, so a `false` here means the
    /// shell fired an unregistered id.
    pub fn record_use(&mut self, id: &CommandId) -> bool {
        self.record_use_at(id, now_ms())
    }

    /// [`CommandPalette::record_use`] with an explicit firing time
    /// (milliseconds since the Unix epoch) — restored sessions, tests
    /// and remote clocks.
    pub fn record_use_at(&mut self, id: &CommandId, at_ms: u64) -> bool {
        if !self.registry.contains(id) {
            return false;
        }
        let seq = self.alloc_seq();
        let usage = self.usage.entry(id.clone()).or_default();
        usage.use_count = usage.use_count.saturating_add(1);
        usage.last_used_ms = Some(at_ms);
        usage.seq = seq;
        true
    }

    /// Drops the recorded usage of `id`, returning whether any was
    /// recorded.
    pub fn forget(&mut self, id: &CommandId) -> bool {
        self.usage.remove(id).is_some()
    }

    /// Drops all recorded usage history.
    pub fn clear_history(&mut self) {
        self.usage.clear();
    }

    /// Exports the usage history in use-sequence order (oldest firing
    /// first) for persistence; see [`UsageRecord`].
    pub fn export_history(&self) -> Vec<UsageRecord> {
        let mut records: Vec<(&CommandId, &PaletteUsage)> = self.usage.iter().collect();
        records.sort_by_key(|(_, usage)| usage.seq);
        records
            .into_iter()
            .map(|(id, usage)| UsageRecord {
                id: id.to_string(),
                use_count: usage.use_count,
                last_used_ms: usage.last_used_ms,
            })
            .collect()
    }

    /// Imports records previously produced by
    /// [`CommandPalette::export_history`], applying them in order
    /// (for a repeated id the last record wins) and re-stamping the
    /// use sequence in that order, so ranking is preserved exactly.
    /// Records naming unregistered commands are skipped. Returns how
    /// many records were applied.
    pub fn import_history(&mut self, records: &[UsageRecord]) -> usize {
        let mut applied = 0;
        for record in records {
            let id = CommandId::new(record.id.clone());
            if !self.registry.contains(&id) {
                continue;
            }
            let seq = self.alloc_seq();
            self.usage.insert(
                id,
                PaletteUsage {
                    use_count: record.use_count,
                    last_used_ms: record.last_used_ms,
                    seq,
                },
            );
            applied += 1;
        }
        applied
    }

    /// The top `limit` hits for `query`, ranked as described in the
    /// module docs, with "now" taken from the system clock.
    pub fn query(&self, query: &str, limit: usize) -> Vec<PaletteHit<'a>> {
        self.query_at(query, limit, now_ms())
    }

    /// [`CommandPalette::query`] with an explicit "now" (milliseconds
    /// since the Unix epoch) for recency decay — restored sessions,
    /// tests, and benchmarks.
    ///
    /// The query is trimmed. An empty query matches every command and
    /// ranks purely by boost (the most-recently-used list, then
    /// frequency, then title). A non-empty query returns only fuzzy
    /// matches. `limit == 0` returns nothing.
    pub fn query_at(&self, query: &str, limit: usize, now_ms: u64) -> Vec<PaletteHit<'a>> {
        if limit == 0 {
            return Vec::new();
        }
        let query = query.trim();
        let mut ranked: Vec<(PaletteHit<'a>, u64)> = Vec::new();
        for command in self.registry.iter() {
            let (fuzzy_score, matched_field, indices) = if query.is_empty() {
                (0, MatchedField::Title, Vec::new())
            } else {
                match best_match(query, command) {
                    Some(found) => found,
                    None => continue,
                }
            };
            let usage = self.usage.get(&command.id).copied().unwrap_or_default();
            let boost = boost_for(&usage, &self.config, now_ms);
            ranked.push((
                PaletteHit {
                    command,
                    score: fuzzy_score.saturating_add(boost),
                    fuzzy_score,
                    boost,
                    matched_field,
                    indices,
                    use_count: usage.use_count,
                    last_used_ms: usage.last_used_ms,
                },
                usage.seq,
            ));
        }
        ranked.sort_by(|(a, a_seq), (b, b_seq)| rank_cmp(a, *a_seq, b, *b_seq));
        ranked.truncate(limit);
        ranked.into_iter().map(|(hit, _)| hit).collect()
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        seq
    }
}

/// The best fuzzy match of `query` over a command's fields, in the
/// priority order documented on [`MatchedField`]: a later field only
/// wins with a strictly higher score.
fn best_match(query: &str, command: &Command) -> Option<(i32, MatchedField, Vec<u32>)> {
    let mut best: Option<(i32, MatchedField, Vec<u32>)> = None;
    for (field, text) in [
        (MatchedField::Title, command.title.as_str()),
        (MatchedField::Id, command.id.as_str()),
        (MatchedField::Category, command.category.as_str()),
        (
            MatchedField::Description,
            command.description.as_deref().unwrap_or_default(),
        ),
    ] {
        if text.is_empty() {
            continue;
        }
        let Some(matched) = fuzzy_match(query, text) else {
            continue;
        };
        let wins = match &best {
            None => true,
            Some((best_score, _, _)) => matched.score > *best_score,
        };
        if wins {
            best = Some((matched.score, field, matched.indices));
        }
    }
    best
}

/// Best-first ordering: combined score, then last-used time, then use
/// sequence, then use count, then title, then id. `Less` means `a`
/// ranks before `b`. Total for any two distinct commands because ids
/// are unique.
fn rank_cmp(a: &PaletteHit<'_>, a_seq: u64, b: &PaletteHit<'_>, b_seq: u64) -> Ordering {
    b.score
        .cmp(&a.score)
        .then_with(|| b.last_used_ms.cmp(&a.last_used_ms))
        .then_with(|| b_seq.cmp(&a_seq))
        .then_with(|| b.use_count.cmp(&a.use_count))
        .then_with(|| a.command.title.cmp(&b.command.title))
        .then_with(|| a.command.id.cmp(&b.command.id))
}

/// Recency + frequency bonus for one usage record at `now_ms`.
/// Timestamps in the future (clock skew, restored sessions) count as
/// age zero; never-used commands get no bonus.
fn boost_for(usage: &PaletteUsage, config: &PaletteConfig, now_ms: u64) -> i32 {
    let mut boost: i64 = 0;
    if config.recency_boost != 0 {
        if let Some(at) = usage.last_used_ms {
            let half_life = config.recency_half_life_ms.max(1);
            let age = now_ms.saturating_sub(at);
            // Past 64 half-lives the decayed bonus truncates to zero
            // for any configurable boost; skip the powf there (and for
            // the never-used majority).
            if age < half_life.saturating_mul(64) {
                let decay = 0.5_f64.powf(age as f64 / half_life as f64);
                boost += (f64::from(config.recency_boost) * decay) as i64;
            }
        }
    }
    if config.frequency_per_use != 0 && config.max_frequency_boost > 0 {
        let per_use = i64::from(config.frequency_per_use);
        let count = i64::try_from(usage.use_count.min(u64::from(i32::MAX as u32))).unwrap_or(0);
        boost += (count * per_use).min(i64::from(config.max_frequency_boost));
    }
    boost.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// Milliseconds since the Unix epoch (0 before it, saturating after).
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::CommandRegistry;
    use proptest::prelude::*;

    #[test]
    fn fuzzy_ranking_prefers_exact_title() {
        let registry = CommandRegistry::with_defaults();
        let palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        let hits = palette.query_at("toggle term", 5, 1_000);
        assert_eq!(hits[0].command.id.as_str(), "workbench.toggleTerminal");
        assert_eq!(hits[0].matched_field, MatchedField::Title);
        assert_eq!(hits[0].boost, 0, "never used: no boost");
        assert_eq!(hits[0].score, hits[0].fuzzy_score);
        // Every returned hit really fuzzy-matches the query in its field.
        for hit in &hits {
            let text = match hit.matched_field {
                MatchedField::Title => hit.command.title.as_str(),
                MatchedField::Id => hit.command.id.as_str(),
                MatchedField::Category => hit.command.category.as_str(),
                MatchedField::Description => hit.command.description.as_deref().unwrap_or(""),
            };
            let matched = fuzzy_match("toggle term", text).expect("hit must match");
            assert_eq!(matched.score, hit.fuzzy_score);
            assert_eq!(matched.indices, hit.indices);
        }
    }

    #[test]
    fn matches_id_category_and_description_fields() {
        let registry = CommandRegistry::with_defaults();
        let palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        // Category match: every editor command matches "editor".
        let hits = palette.query_at("editor", 50, 0);
        assert!(hits.iter().all(|h| {
            h.matched_field == MatchedField::Title
                || h.matched_field == MatchedField::Id
                || h.matched_field == MatchedField::Category
        }));
        assert!(
            hits.iter().any(|h| h.command.id.as_str() == "editor.undo"),
            "editor.undo matches via id/category"
        );
        // Description-only word: "modal" appears only in a description.
        let hits = palette.query_at("modal", 5, 0);
        assert_eq!(hits[0].command.id.as_str(), "vim.toggleMode");
        assert_eq!(hits[0].matched_field, MatchedField::Description);
        // No match at all.
        assert!(palette.query_at("zzzzzz", 5, 0).is_empty());
        assert!(palette.query_at("toggle", 0, 0).is_empty(), "limit 0");
    }

    #[test]
    fn empty_query_is_mru_then_title_order() {
        let registry = CommandRegistry::with_defaults();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        let all = palette.query_at("", 500, 10_000);
        assert_eq!(all.len(), registry.len(), "empty query lists everything");
        // Never used: alphabetical by title (boost ties broken by title).
        let titles: Vec<&str> = all.iter().map(|h| h.command.title.as_str()).collect();
        let mut sorted = titles.clone();
        sorted.sort();
        assert_eq!(titles, sorted);
        assert!(all
            .iter()
            .all(|h| h.fuzzy_score == 0 && h.indices.is_empty()));

        palette.record_use_at(&CommandId::new("editor.undo"), 9_000);
        palette.record_use_at(&CommandId::new("tasks.run"), 10_000);
        let mru = palette.query_at("  ", 2, 10_000);
        assert_eq!(mru[0].command.id.as_str(), "tasks.run", "most recent first");
        assert_eq!(mru[1].command.id.as_str(), "editor.undo");
        assert_eq!(mru[0].use_count, 1);
        assert_eq!(mru[0].last_used_ms, Some(10_000));
    }

    #[test]
    fn recency_decay_and_frequency_caps() {
        let mut registry = CommandRegistry::new();
        registry
            .register(Command::new("a.one", "Same", "editor"))
            .unwrap();
        registry
            .register(Command::new("b.two", "Same", "editor"))
            .unwrap();
        let config = PaletteConfig {
            recency_half_life_ms: 1_000,
            ..PaletteConfig::default()
        };
        let mut palette = CommandPalette::from_registry(&registry, config);
        palette.record_use_at(&CommandId::new("b.two"), 10_000);
        let hits = palette.query_at("same", 2, 10_000);
        assert_eq!(hits[0].command.id.as_str(), "b.two");
        assert_eq!(hits[0].fuzzy_score, hits[1].fuzzy_score);
        assert_eq!(hits[0].boost, 24 + 2, "fresh recency plus one use");
        assert_eq!(hits[1].boost, 0);
        // One half-life later the recency bonus halves (24 -> 12).
        let hits = palette.query_at("same", 2, 11_000);
        let b = hits
            .iter()
            .find(|h| h.command.id.as_str() == "b.two")
            .unwrap();
        assert_eq!(b.boost, 12 + 2);
        // Far future: recency decayed away, frequency remains but capped.
        for _ in 0..30 {
            palette.record_use_at(&CommandId::new("b.two"), 10_000);
        }
        let hits = palette.query_at("same", 2, 10_000 + 100_000);
        let b = hits
            .iter()
            .find(|h| h.command.id.as_str() == "b.two")
            .unwrap();
        assert_eq!(b.boost, 20, "frequency bonus caps at max_frequency_boost");
        assert_eq!(b.use_count, 31);
    }

    #[test]
    fn record_use_unknown_and_forget() {
        let registry = CommandRegistry::with_defaults();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        assert!(!palette.record_use_at(&CommandId::new("no.such"), 1));
        assert!(!palette.contains(&CommandId::new("no.such")));
        assert!(palette.record_use_at(&CommandId::new("editor.undo"), 5));
        assert!(palette.record_use_at(&CommandId::new("editor.undo"), 6));
        let usage = palette.usage(&CommandId::new("editor.undo")).unwrap();
        assert_eq!(usage.use_count(), 2);
        assert_eq!(usage.last_used_ms(), Some(6));
        assert!(palette.forget(&CommandId::new("editor.undo")));
        assert!(!palette.forget(&CommandId::new("editor.undo")));
        assert_eq!(palette.history_len(), 0);
    }

    #[test]
    fn export_import_roundtrip_preserves_ranking() {
        let registry = CommandRegistry::with_defaults();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        palette.record_use_at(&CommandId::new("editor.undo"), 1_000);
        palette.record_use_at(&CommandId::new("tasks.run"), 2_000);
        palette.record_use_at(&CommandId::new("editor.undo"), 3_000);
        let exported = palette.export_history();
        assert_eq!(exported.len(), 2);
        // Sequence order: tasks.run fired (seq 2) … undo last fired seq 3,
        // so undo sorts after tasks.run in export order.
        assert_eq!(exported[0].id, "tasks.run");
        assert_eq!(exported[1].id, "editor.undo");
        assert_eq!(exported[1].use_count, 2);

        let json = serde_json::to_string(&exported).unwrap();
        let restored: Vec<UsageRecord> = serde_json::from_str(&json).unwrap();
        let mut copy = CommandPalette::from_registry(&registry, PaletteConfig::default());
        assert_eq!(copy.import_history(&restored), 2);
        let before = palette.query_at("", 5, 4_000);
        let after = copy.query_at("", 5, 4_000);
        let ids = |hits: &[PaletteHit<'_>]| {
            hits.iter()
                .map(|h| h.command.id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(&before), ids(&after));
        assert_eq!(
            copy.usage(&CommandId::new("editor.undo"))
                .unwrap()
                .use_count(),
            2
        );
        // Unknown records are skipped, not stored.
        let stray = vec![UsageRecord {
            id: "gone.command".into(),
            use_count: 9,
            last_used_ms: Some(1),
        }];
        assert_eq!(copy.import_history(&stray), 0);
        assert!(!copy.contains(&CommandId::new("gone.command")));
    }

    #[test]
    fn future_timestamps_count_as_just_used() {
        let registry = CommandRegistry::with_defaults();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        palette.record_use_at(&CommandId::new("editor.undo"), 10_000);
        let hits = palette.query_at("", 1, 0);
        assert_eq!(hits[0].command.id.as_str(), "editor.undo");
        assert_eq!(hits[0].boost, 24 + 2, "age clamps to zero, never negative");
    }

    #[test]
    fn smart_case_is_inherited() {
        let registry = CommandRegistry::with_defaults();
        let palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        assert!(!palette.query_at("Toggle", 5, 0).is_empty());
        assert!(
            palette.query_at("TOGGLE", 5, 0).is_empty(),
            "uppercase query is case-sensitive; no title has TOGGLE"
        );
    }

    #[test]
    fn config_defaults_and_palette_accessors() {
        let config = PaletteConfig::default();
        assert_eq!(config.recency_boost, 24);
        assert_eq!(config.recency_half_life_ms, 7 * 24 * 60 * 60 * 1000);
        assert_eq!(config.frequency_per_use, 2);
        assert_eq!(config.max_frequency_boost, 20);

        // The zero-usage record reads back as zero/None.
        let zero = PaletteUsage::default();
        assert_eq!(zero.use_count(), 0);
        assert_eq!(zero.last_used_ms(), None);

        let registry = CommandRegistry::with_defaults();
        let custom = PaletteConfig {
            recency_boost: 3,
            ..PaletteConfig::default()
        };
        let palette = CommandPalette::from_registry(&registry, custom);
        assert_eq!(palette.config(), &custom);
        assert_eq!(palette.command_count(), registry.len());
        assert_eq!(palette.history_len(), 0);
        assert_eq!(palette.usage(&CommandId::new("editor.undo")), None);
        assert!(!palette.contains(&CommandId::new("editor.undo")));
        // A limit far beyond the match count is just "everything".
        let all = palette.query_at("", usize::MAX, 0);
        assert_eq!(all.len(), registry.len());
    }

    #[test]
    fn clear_history_drops_everything() {
        let registry = CommandRegistry::with_defaults();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        palette.record_use_at(&CommandId::new("editor.undo"), 100);
        palette.record_use_at(&CommandId::new("tasks.run"), 200);
        assert_eq!(palette.history_len(), 2);

        palette.clear_history();
        assert_eq!(palette.history_len(), 0);
        assert!(!palette.contains(&CommandId::new("editor.undo")));
        assert_eq!(palette.usage(&CommandId::new("editor.undo")), None);
        assert!(palette.export_history().is_empty());
        let hits = palette.query_at("undo", 5, 300);
        let hit = hits.iter().find(|h| h.command.id.as_str() == "editor.undo").unwrap();
        assert_eq!(hit.boost, 0);
        assert_eq!(hit.use_count, 0);
        assert_eq!(hit.last_used_ms, None);

        // Clearing an empty history is a no-op, not an error.
        palette.clear_history();
        assert_eq!(palette.history_len(), 0);
    }

    #[test]
    fn import_history_last_record_wins_and_replaces_existing() {
        let registry = CommandRegistry::with_defaults();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        palette.record_use_at(&CommandId::new("editor.undo"), 999);
        let records = vec![
            UsageRecord {
                id: "editor.undo".into(),
                use_count: 2,
                last_used_ms: Some(50),
            },
            UsageRecord {
                id: "tasks.run".into(),
                use_count: 3,
                last_used_ms: Some(60),
            },
            UsageRecord {
                id: "editor.undo".into(),
                use_count: 7,
                last_used_ms: Some(70),
            },
            UsageRecord {
                id: "gone.command".into(),
                use_count: 9,
                last_used_ms: Some(80),
            },
        ];
        // Three registered records applied (the repeat counts), one skipped.
        assert_eq!(palette.import_history(&records), 3);
        assert_eq!(palette.history_len(), 2);
        let usage = palette.usage(&CommandId::new("editor.undo")).unwrap();
        assert_eq!(usage.use_count(), 7, "last record replaces, never adds");
        assert_eq!(usage.last_used_ms(), Some(70));
        // Re-stamped sequence follows record order: tasks.run before undo.
        let exported = palette.export_history();
        let ids: Vec<&str> = exported.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["tasks.run", "editor.undo"]);
        // Empty import applies nothing.
        assert_eq!(palette.import_history(&[]), 0);
    }

    #[test]
    fn boost_disable_switches_and_zero_half_life() {
        let mut registry = CommandRegistry::new();
        registry.register(Command::new("b.two", "Same", "editor")).unwrap();
        let boost_of_b = |palette: &CommandPalette<'_>, now: u64| {
            palette
                .query_at("same", 1, now)
                .into_iter()
                .find(|h| h.command.id.as_str() == "b.two")
                .unwrap()
                .boost
        };

        // recency_boost = 0: only the frequency bonus remains.
        let mut no_recency = CommandPalette::from_registry(
            &registry,
            PaletteConfig {
                recency_boost: 0,
                ..PaletteConfig::default()
            },
        );
        no_recency.record_use_at(&CommandId::new("b.two"), 10_000);
        assert_eq!(boost_of_b(&no_recency, 10_000), 2);

        // frequency_per_use = 0: only the recency bonus remains.
        let mut no_freq = CommandPalette::from_registry(
            &registry,
            PaletteConfig {
                frequency_per_use: 0,
                ..PaletteConfig::default()
            },
        );
        no_freq.record_use_at(&CommandId::new("b.two"), 10_000);
        assert_eq!(boost_of_b(&no_freq, 10_000), 24);

        // max_frequency_boost = 0: frequency bonus disabled too.
        let mut no_cap = CommandPalette::from_registry(
            &registry,
            PaletteConfig {
                max_frequency_boost: 0,
                ..PaletteConfig::default()
            },
        );
        no_cap.record_use_at(&CommandId::new("b.two"), 10_000);
        assert_eq!(boost_of_b(&no_cap, 10_000), 24);

        // recency_half_life_ms = 0 is treated as 1ms: full bonus at the
        // firing instant, half a millisecond later decayed by one half-life.
        let mut instant_decay = CommandPalette::from_registry(
            &registry,
            PaletteConfig {
                recency_half_life_ms: 0,
                frequency_per_use: 0,
                ..PaletteConfig::default()
            },
        );
        instant_decay.record_use_at(&CommandId::new("b.two"), 10_000);
        assert_eq!(boost_of_b(&instant_decay, 10_000), 24);
        assert_eq!(boost_of_b(&instant_decay, 10_001), 12);
        // Beyond 64 half-lives the recency bonus is gone entirely.
        assert_eq!(boost_of_b(&instant_decay, 10_000 + 65), 0);
    }

    #[test]
    fn ranking_tie_breaks_by_sequence_then_title_then_id() {
        let mut registry = CommandRegistry::new();
        // Same title and category; registration order is b before a.
        registry.register(Command::new("b.two", "Same", "editor")).unwrap();
        registry.register(Command::new("a.one", "Same", "editor")).unwrap();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());

        // Never used: title ties, so id ascending decides.
        let hits = palette.query_at("", 2, 0);
        assert_eq!(hits[0].command.id.as_str(), "a.one");
        assert_eq!(hits[1].command.id.as_str(), "b.two");

        // Same firing timestamp: the later use sequence (b) wins.
        palette.record_use_at(&CommandId::new("a.one"), 5_000);
        palette.record_use_at(&CommandId::new("b.two"), 5_000);
        let hits = palette.query_at("", 2, 5_000);
        assert_eq!(
            hits[0].command.id.as_str(),
            "b.two",
            "equal last-used time falls through to use sequence"
        );
        assert_eq!(hits[0].boost, hits[1].boost);
    }

    #[test]
    fn matched_field_is_category_or_id_when_only_they_match() {
        let mut registry = CommandRegistry::new();
        registry
            .register(Command::new("x.zebra", "Zebra", "editor"))
            .unwrap();
        registry
            .register(Command::new("editor.undo", "Zebra", "misc"))
            .unwrap();
        let palette = CommandPalette::from_registry(&registry, PaletteConfig::default());

        let hits = palette.query_at("editor", 5, 0);
        let category_hit = hits
            .iter()
            .find(|h| h.command.id.as_str() == "x.zebra")
            .expect("category-only match is returned");
        assert_eq!(category_hit.matched_field, MatchedField::Category);
        assert_eq!(category_hit.indices.len(), "editor".len());

        let hits = palette.query_at("editor.undo", 5, 0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].matched_field, MatchedField::Id);
        assert_eq!(hits[0].indices.len(), "editor.undo".len());
    }

    #[test]
    fn record_use_and_query_use_the_real_clock() {
        let registry = CommandRegistry::with_defaults();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        let before = now_ms();
        assert!(palette.record_use(&CommandId::new("editor.undo")));
        let after = now_ms();
        let usage = palette.usage(&CommandId::new("editor.undo")).unwrap();
        assert_eq!(usage.use_count(), 1);
        let last = usage.last_used_ms().expect("real-clock record has a time");
        assert!(
            (before..=after).contains(&last),
            "{last} outside [{before}, {after}]"
        );
        // The real-clock query wrapper finds it too.
        let hits = palette.query("undo", 5);
        assert_eq!(hits[0].command.id.as_str(), "editor.undo");
        assert_eq!(hits[0].use_count, 1);
    }

    #[test]
    fn record_use_at_overwrites_timestamp_even_when_clock_goes_backwards() {
        let registry = CommandRegistry::with_defaults();
        let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        palette.record_use_at(&CommandId::new("editor.undo"), 10_000);
        palette.record_use_at(&CommandId::new("editor.undo"), 5_000);
        let usage = palette.usage(&CommandId::new("editor.undo")).unwrap();
        assert_eq!(usage.use_count(), 2);
        assert_eq!(usage.last_used_ms(), Some(5_000));
    }

    #[test]
    fn usage_record_serde_spelling_includes_null_last_used() {
        let record = UsageRecord {
            id: "editor.undo".to_string(),
            use_count: 3,
            last_used_ms: None,
        };
        let text = serde_json::to_string(&record).unwrap();
        assert_eq!(
            text,
            r#"{"id":"editor.undo","use_count":3,"last_used_ms":null}"#
        );
        assert_eq!(serde_json::from_str::<UsageRecord>(&text).unwrap(), record);

        let registry = CommandRegistry::with_defaults();
        let palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
        assert!(palette.export_history().is_empty());
    }

    // ---- property tests ----

    const POOL: [(&str, &str, &str); 6] = [
        ("a.one", "Toggle Terminal", "workbench"),
        ("b.two", "Toggle Wrap", "workbench"),
        ("a.three", "Find Next", "editor"),
        ("b.four", "Find Previous", "editor"),
        ("c.five", "Run Task", "tasks"),
        ("d.six", "Format Document", "editor"),
    ];

    fn pool_registry() -> CommandRegistry {
        let mut registry = CommandRegistry::new();
        for (i, (id, title, category)) in POOL.iter().enumerate() {
            let command = if i == 4 {
                Command::new(*id, *title, *category).with_description("Build and run it now")
            } else {
                Command::new(*id, *title, *category)
            };
            registry.register(command).unwrap();
        }
        registry
    }

    fn field_text<'x>(hit: &PaletteHit<'x>, field: MatchedField) -> &'x str {
        match field {
            MatchedField::Title => hit.command.title.as_str(),
            MatchedField::Id => hit.command.id.as_str(),
            MatchedField::Category => hit.command.category.as_str(),
            MatchedField::Description => hit.command.description.as_deref().unwrap_or(""),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Random use histories: queries stay sorted, score-honest and
        /// complete (every match within the limit is returned).
        #[test]
        fn query_invariants(
            ops in proptest::collection::vec((0..POOL.len()+1usize, 0..5u64), 0..10),
            query in "[a-zA-Z .]{0,6}",
            limit in 0..=8usize,
        ) {
            let registry = pool_registry();
            let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
            let mut counts = std::collections::HashMap::new();
            for &(pick, t) in &ops {
                if pick < POOL.len() {
                    let id = CommandId::new(POOL[pick].0);
                    prop_assert!(palette.record_use_at(&id, 1_000 + t*1_000));
                    *counts.entry(POOL[pick].0).or_insert(0u64) += 1;
                } else {
                    // One past the pool: an unregistered id records nothing.
                    prop_assert!(!palette.record_use_at(&CommandId::new("x.unknown"), 1_000));
                }
            }
            let now = 6_000u64;
            let hits = palette.query_at(&query, limit, now);
            let trimmed = query.trim();
            prop_assert!(hits.len() <= limit);

            // Completeness: all fuzzy matches (every command for an
            // empty query), capped at the limit.
            let matching = registry.iter().filter(|cmd| {
                trimmed.is_empty()
                    || [cmd.title.as_str(), cmd.id.as_str(), cmd.category.as_str(),
                        cmd.description.as_deref().unwrap_or("")]
                    .iter().any(|text| fuzzy_match(trimmed, text).is_some())
            }).count();
            prop_assert_eq!(hits.len(), limit.min(matching));

            for (i, hit) in hits.iter().enumerate() {
                // Score composition and highlight honesty.
                prop_assert_eq!(hit.score, hit.fuzzy_score.saturating_add(hit.boost));
                let usage = palette.usage(&hit.command.id).copied().unwrap_or_default();
                prop_assert_eq!(hit.boost, boost_for(&usage, &palette.config, now));
                prop_assert_eq!(hit.use_count, usage.use_count);
                prop_assert_eq!(hit.last_used_ms, usage.last_used_ms);
                if trimmed.is_empty() {
                    prop_assert_eq!(hit.fuzzy_score, 0);
                    prop_assert!(hit.indices.is_empty());
                } else {
                    let text = field_text(hit, hit.matched_field);
                    let matched = fuzzy_match(trimmed, text).expect("hit field must match");
                    prop_assert_eq!(hit.fuzzy_score, matched.score);
                    prop_assert_eq!(&hit.indices, &matched.indices);
                }
                // Order: no later hit outranks an earlier one.
                if i > 0 {
                    let prev = &hits[i-1];
                    let prev_seq = palette.usage(&prev.command.id).map(|u| u.seq).unwrap_or(0);
                    let seq = palette.usage(&hit.command.id).map(|u| u.seq).unwrap_or(0);
                    prop_assert_eq!(
                        rank_cmp(prev, prev_seq, hit, seq),
                        Ordering::Less,
                        "hits out of order at {}",
                        i
                    );
                }
            }
            for (id, count) in &counts {
                prop_assert_eq!(palette.usage(&CommandId::new(*id)).unwrap().use_count(), *count);
            }
        }

        /// Arbitrary queries and histories never panic, and exported
        /// history re-imports to the same ranking.
        #[test]
        fn export_import_preserves_ranking(
            ops in proptest::collection::vec((0..POOL.len(), 0..5u64), 0..10),
            query in "[a-z]{0,5}",
        ) {
            let registry = pool_registry();
            let mut palette = CommandPalette::from_registry(&registry, PaletteConfig::default());
            for &(pick, t) in &ops {
                palette.record_use_at(&CommandId::new(POOL[pick].0), 1_000 + t*1_000);
            }
            let exported = palette.export_history();
            let json = serde_json::to_string(&exported).unwrap();
            let restored: Vec<UsageRecord> = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(&restored, &exported);
            let mut copy = CommandPalette::from_registry(&registry, PaletteConfig::default());
            prop_assert_eq!(copy.import_history(&restored), exported.len());
            prop_assert_eq!(copy.export_history(), exported);
            let before: Vec<&str> = palette.query_at(&query, 6, 6_000)
                .iter().map(|h| h.command.id.as_str()).collect();
            let after: Vec<&str> = copy.query_at(&query, 6, 6_000)
                .iter().map(|h| h.command.id.as_str()).collect();
            prop_assert_eq!(&before, &after);
        }
    }
}
