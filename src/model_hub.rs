//! The unified `/model` picker: search across every configured provider at once,
//! with pinned favorites, recent models, and provider filter pills.
//!
//! ```text
//! ╭─ MODELS ─────────────────────────────────────────────────────────────╮
//! │ [All]  Kojo (12)  OpenRouter (501)  Ollama (4)          + Add (^A)  │
//! │ ❯ type to filter across all providers…                              │
//! │ ──────────────────────────────────────────────────────────────────── │
//! │   PINNED                                                            │
//! │ ❯ ★ ● openrouter/anthropic/claude-opus-4       200k ctx   $15/$75   │
//! │   RECENT                                                            │
//! │       ollama/qwen3-coder                        32k ctx   local     │
//! │   ALL MODELS                                                        │
//! │       kojo/kojo                                  1m ctx             │
//! │ ──────────────────────────────────────────────────────────────────── │
//! │   Claude Opus 4 · 200k ctx · 32k out · $15/$75 per M · reasoning    │
//! │ ──────────────────────────────────────────────────────────────────── │
//! │   enter switch · tab provider · ^P pin · ^E effort · ^A add · esc   │
//! ╰──────────────────────────────────────────────────────────────────────╯
//! ```

use std::collections::{HashMap, HashSet};

use crate::config::Settings;
use crate::model_info::ModelCard;
use crate::providers::{join_ref, split_ref};

/// Provider filter pill at the top of the `/model` picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderFilter {
    All,
    Provider { id: String, name: String },
}

/// What a provider's model list is currently doing.
#[derive(Debug, Clone, PartialEq)]
pub enum Catalog {
    Idle,
    Loading,
    Ready(Vec<ModelCard>),
    Failed(String),
}

impl Catalog {
    /// Short count/status badge shown on a provider pill.
    pub fn annotation(&self) -> String {
        match self {
            Catalog::Idle => "—".to_owned(),
            Catalog::Loading => "…".to_owned(),
            Catalog::Ready(cards) => cards.len().to_string(),
            Catalog::Failed(_) => "!".to_owned(),
        }
    }

    pub fn cards(&self) -> &[ModelCard] {
        match self {
            Catalog::Ready(cards) => cards,
            _ => &[],
        }
    }
}

/// What Enter on a model does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    /// Switch the session and default model to the chosen `provider/model`.
    Use,
    /// Assign the chosen `provider/model` to a background role (`aux`, `review`, etc.).
    Assign(String),
}

/// One selectable model item in the unified picker.
#[derive(Debug, Clone)]
pub struct ModelEntry {
    /// Full `provider/model` reference.
    pub reference: String,
    pub provider: String,
    pub provider_name: String,
    pub model: String,
    pub card: Option<ModelCard>,
    pub active: bool,
    pub favorite: bool,
    pub recent: bool,
    /// Short summary of per-model overrides (`1m ctx · high`), if any.
    pub overrides: String,
}

/// A rendered row in the picker body: either a non-selectable section header
/// or an index into [`ModelList::entries`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRow {
    Section(&'static str),
    Model(usize),
}

/// The built picker list: flat selectable entries plus visual rows (with
/// section headers when the search box is empty).
#[derive(Debug, Clone, Default)]
pub struct ModelList {
    pub entries: Vec<ModelEntry>,
    pub rows: Vec<ListRow>,
}

/// The unified `/model` picker state.
#[derive(Debug, Clone)]
pub struct ModelHub {
    pub filters: Vec<ProviderFilter>,
    pub filter_index: usize,
    /// Live search query — typing always filters immediately.
    pub search: String,
    /// Cursor index into `ModelList::entries`.
    pub selected: usize,
    /// First visible row index in `ModelList::rows`.
    pub window: usize,
    pub pick: Pick,
}

impl ModelHub {
    /// Open the picker across all configured providers.
    pub fn new(settings: &Settings) -> Self {
        let mut filters = vec![ProviderFilter::All];
        for (id, provider) in &settings.providers {
            filters.push(ProviderFilter::Provider {
                id: id.clone(),
                name: provider.display_name(id).to_owned(),
            });
        }
        Self {
            filters,
            filter_index: 0,
            search: String::new(),
            selected: 0,
            window: 0,
            pick: Pick::Use,
        }
    }

    /// Open the picker pre-filled with a search query.
    pub fn with_query(settings: &Settings, query: &str) -> Self {
        let mut hub = Self::new(settings);
        hub.search = query.trim().to_owned();
        hub
    }

    /// Open the picker scoped to a single provider.
    pub fn for_provider(settings: &Settings, provider: &str) -> Self {
        let mut hub = Self::new(settings);
        if let Some(index) = hub
            .filters
            .iter()
            .position(|filter| matches!(filter, ProviderFilter::Provider { id, .. } if id == provider))
        {
            hub.filter_index = index;
        }
        hub
    }

    /// Open the picker to assign a model to `role` (`default`, `aux`, `review`, …).
    pub fn assigning(settings: &Settings, role: &str) -> Self {
        let mut hub = Self::new(settings);
        hub.pick = Pick::Assign(role.to_owned());
        hub
    }

    pub fn current_filter(&self) -> &ProviderFilter {
        self.filters.get(self.filter_index).unwrap_or(&ProviderFilter::All)
    }

    /// The provider id currently filtered to, or `None` when showing all providers.
    pub fn scoped_provider(&self) -> Option<&str> {
        match self.current_filter() {
            ProviderFilter::Provider { id, .. } => Some(id),
            ProviderFilter::All => None,
        }
    }

    /// Step to the next/previous provider filter pill, wrapping around.
    pub fn cycle_filter(&mut self, delta: isize) {
        let count = self.filters.len() as isize;
        if count <= 1 {
            return;
        }
        self.filter_index = (self.filter_index as isize + delta).rem_euclid(count) as usize;
        self.reset_body();
    }

    pub fn select_filter(&mut self, index: usize) {
        if index < self.filters.len() && index != self.filter_index {
            self.filter_index = index;
            self.reset_body();
        }
    }

    pub fn reset_body(&mut self) {
        self.selected = 0;
        self.window = 0;
    }

    pub fn move_selection(&mut self, delta: isize, list: &ModelList, visible: usize) {
        let len = list.entries.len();
        if len == 0 {
            self.selected = 0;
            self.window = 0;
            return;
        }
        self.selected = (self.selected as isize + delta).clamp(0, len as isize - 1) as usize;
        self.scroll_into_view(list, visible);
    }

    pub fn scroll_into_view(&mut self, list: &ModelList, visible: usize) {
        let len = list.entries.len();
        if visible == 0 || len == 0 {
            self.selected = 0;
            self.window = 0;
            return;
        }
        self.selected = self.selected.min(len - 1);
        let row_pos = list
            .rows
            .iter()
            .position(|row| matches!(row, ListRow::Model(idx) if *idx == self.selected))
            .unwrap_or(0);
        // Include a section header directly above row_pos when scrolling up to the first item in a section.
        let desired_top = if row_pos > 0 && matches!(list.rows[row_pos - 1], ListRow::Section(_)) {
            row_pos - 1
        } else {
            row_pos
        };
        let max_window = list.rows.len().saturating_sub(visible);
        self.window = self.window.min(max_window);
        if desired_top < self.window {
            self.window = desired_top;
        } else if row_pos >= self.window + visible {
            self.window = row_pos + 1 - visible;
        }
    }
}

/// Build the unified model list across all configured providers (or one
/// filtered provider), grouped into Pinned / Recent / All when unfiltered and
/// fuzzy-ranked when searching.
pub fn build_list(
    settings: &Settings,
    catalogs: &HashMap<String, Catalog>,
    filter: &ProviderFilter,
    query: &str,
    active_ref: &str,
) -> ModelList {
    let provider_matches = |provider: &str| match filter {
        ProviderFilter::All => settings.providers.contains_key(provider),
        ProviderFilter::Provider { id, .. } => provider == id,
    };

    // Index every discovered card by `provider/model`.
    let mut card_map: HashMap<String, ModelCard> = HashMap::new();
    let mut catalog_refs: Vec<String> = Vec::new();
    for (id, _) in &settings.providers {
        if !provider_matches(id) {
            continue;
        }
        if let Some(catalog) = catalogs.get(id) {
            for card in catalog.cards() {
                let reference = join_ref(id, &card.id);
                card_map.insert(reference.clone(), card.clone());
                catalog_refs.push(reference);
            }
        }
    }

    let fav_set: HashSet<&str> = settings.favorites.iter().map(String::as_str).collect();
    let recent_set: HashSet<&str> = settings.recent_models.iter().map(String::as_str).collect();

    let make_entry = |reference: &str| -> Option<ModelEntry> {
        let (provider, model) = split_ref(reference)?;
        if !provider_matches(provider) {
            return None;
        }
        let provider_name = settings
            .providers
            .get(provider)
            .map(|cfg| cfg.display_name(provider).to_owned())
            .unwrap_or_else(|| provider.to_owned());
        let overrides = settings.models.get(reference).map(|m| m.summary()).unwrap_or_default();
        Some(ModelEntry {
            reference: reference.to_owned(),
            provider: provider.to_owned(),
            provider_name,
            model: model.to_owned(),
            card: card_map.get(reference).cloned(),
            active: reference == active_ref,
            favorite: fav_set.contains(reference),
            recent: recent_set.contains(reference),
            overrides,
        })
    };

    let query = query.trim().to_ascii_lowercase();
    if !query.is_empty() {
        // Deduplicate every known model reference (favorites + recents + active + catalog).
        let mut seen = HashSet::new();
        let mut candidates = Vec::new();
        for reference in settings
            .favorites
            .iter()
            .chain(settings.recent_models.iter())
            .chain(std::iter::once(&active_ref.to_owned()))
            .chain(catalog_refs.iter())
        {
            if !reference.is_empty() && seen.insert(reference.clone())
                && let Some(entry) = make_entry(reference)
            {
                candidates.push(entry);
            }
        }
        let mut scored: Vec<(usize, bool, bool, ModelEntry)> = candidates
            .into_iter()
            .filter_map(|entry| {
                let ref_score = score(&entry.reference.to_ascii_lowercase(), &query);
                let model_score = score(&entry.model.to_ascii_lowercase(), &query);
                let name_score = entry
                    .card
                    .as_ref()
                    .and_then(|c| c.name.as_deref())
                    .and_then(|n| score(&n.to_ascii_lowercase(), &query));
                let best = [model_score, ref_score, name_score].into_iter().flatten().min()?;
                let fav = entry.favorite;
                let rec = entry.recent || entry.active;
                Some((best, !fav, !rec, entry))
            })
            .collect();
        scored.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.3.reference.cmp(&b.3.reference))
        });
        let mut list = ModelList::default();
        for (_, _, _, entry) in scored {
            let idx = list.entries.len();
            list.entries.push(entry);
            list.rows.push(ListRow::Model(idx));
        }
        return list;
    }

    // Unfiltered: grouped into Pinned → Recent → All models.
    let mut list = ModelList::default();
    let mut placed: HashSet<String> = HashSet::new();

    let pinned: Vec<ModelEntry> = settings
        .favorites
        .iter()
        .filter(|r| placed.insert((*r).clone()))
        .filter_map(|r| make_entry(r))
        .collect();
    if !pinned.is_empty() {
        list.rows.push(ListRow::Section("Pinned"));
        for entry in pinned {
            let idx = list.entries.len();
            list.entries.push(entry);
            list.rows.push(ListRow::Model(idx));
        }
    }

    let mut recent_refs: Vec<String> = Vec::new();
    if !active_ref.is_empty() && !placed.contains(active_ref) {
        recent_refs.push(active_ref.to_owned());
    }
    for r in &settings.recent_models {
        if !placed.contains(r) && !recent_refs.contains(r) {
            recent_refs.push(r.clone());
        }
    }
    let recents: Vec<ModelEntry> = recent_refs
        .into_iter()
        .filter_map(|r| {
            let entry = make_entry(&r)?;
            placed.insert(r);
            Some(entry)
        })
        .collect();
    if !recents.is_empty() {
        list.rows.push(ListRow::Section("Recent"));
        for entry in recents {
            let idx = list.entries.len();
            list.entries.push(entry);
            list.rows.push(ListRow::Model(idx));
        }
    }

    let all: Vec<ModelEntry> = catalog_refs
        .into_iter()
        .filter(|r| placed.insert(r.clone()))
        .filter_map(|r| make_entry(&r))
        .collect();
    if !all.is_empty() {
        if !list.rows.is_empty() {
            list.rows.push(ListRow::Section("All models"));
        }
        for entry in all {
            let idx = list.entries.len();
            list.entries.push(entry);
            list.rows.push(ListRow::Model(idx));
        }
    }

    list
}

/// Filter `cards` by `query`, best match first.
pub fn filter<'a>(cards: &'a [ModelCard], query: &str) -> Vec<&'a ModelCard> {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return cards.iter().collect();
    }
    let mut scored: Vec<(usize, &ModelCard)> = cards
        .iter()
        .filter_map(|card| score(&card.id.to_ascii_lowercase(), &query).map(|score| (score, card)))
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));
    scored.into_iter().map(|(_, card)| card).collect()
}

/// Subsequence match cost: the span of `haystack` the match had to stretch
/// across, so a tight run scores better than characters scattered end to end.
fn score(haystack: &str, needle: &str) -> Option<usize> {
    let mut start = None;
    let mut end = 0usize;
    let mut chars = haystack.char_indices();
    for wanted in needle.chars() {
        let (index, _) = chars.find(|(_, ch)| *ch == wanted)?;
        start.get_or_insert(index);
        end = index;
    }
    Some(end - start.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::ProviderConfig;

    fn settings() -> Settings {
        let mut settings = Settings { model: "kojo/kojo".to_owned(), ..Settings::default() };
        settings
            .providers
            .insert("kojo".to_owned(), ProviderConfig::from_preset(crate::providers::preset("kojo").unwrap()));
        settings.providers.insert(
            "llama".to_owned(),
            ProviderConfig { name: String::new(), base_url: "http://localhost:8080/v1".into(), ..Default::default() },
        );
        settings.favorites.push("kojo/kojo".to_owned());
        settings.recent_models = vec!["kojo/kojo".to_owned(), "llama/qwen-3-4b".to_owned()];
        settings
    }

    fn card(id: &str) -> ModelCard {
        ModelCard { id: id.to_owned(), ..ModelCard::default() }
    }

    #[test]
    fn filters_start_with_all_then_each_provider() {
        let hub = ModelHub::new(&settings());
        assert_eq!(hub.filters[0], ProviderFilter::All);
        assert!(matches!(&hub.filters[1], ProviderFilter::Provider { id, name } if id == "kojo" && name == "Kojo"));
        assert!(matches!(&hub.filters[2], ProviderFilter::Provider { id, name } if id == "llama" && name == "llama"));
    }

    #[test]
    fn build_list_groups_pinned_recent_and_all_and_searches_across_providers() {
        let settings = settings();
        let mut catalogs = HashMap::new();
        catalogs.insert("kojo".to_owned(), Catalog::Ready(vec![card("kojo"), card("claude-sonnet-4.5")]));
        catalogs.insert("llama".to_owned(), Catalog::Ready(vec![card("qwen-3-4b"), card("llama-3-70b")]));

        let list = build_list(&settings, &catalogs, &ProviderFilter::All, "", "kojo/kojo");
        assert_eq!(list.entries.len(), 4);
        assert_eq!(list.entries[0].reference, "kojo/kojo");
        assert!(list.entries[0].favorite && list.entries[0].active);
        assert_eq!(list.entries[1].reference, "llama/qwen-3-4b");
        assert!(list.entries[1].recent);

        // Searching across all providers finds models from both providers at once.
        let searched = build_list(&settings, &catalogs, &ProviderFilter::All, "qwen", "kojo/kojo");
        assert_eq!(searched.entries.len(), 1);
        assert_eq!(searched.entries[0].reference, "llama/qwen-3-4b");
    }

    #[test]
    fn filtering_matches_a_subsequence_and_ranks_tight_runs_first() {
        let cards = vec![
            card("anthropic/claude-sonnet-4.5"),
            card("openai/gpt-5"),
            card("meta/llama-3-70b-chat-optimised-nightly"),
        ];
        assert_eq!(filter(&cards, "sonnet").len(), 1);
        assert_eq!(filter(&cards, "clsonnet").len(), 1);
        assert!(filter(&cards, "zzz").is_empty());
        let scattered = vec![card("google/pathways-turbo"), card("openai/gpt-5")];
        let matched = filter(&scattered, "gpt");
        assert_eq!(matched[0].id, "openai/gpt-5");
    }
}
