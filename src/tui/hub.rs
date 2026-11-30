//! The unified `/model` picker: search across every configured provider at
//! once, pin favorites, switch models in one keypress, or assign background
//! roles.

use super::*;

/// Rows reserved below the list for the rule and the detail line.
pub(super) const HUB_DETAIL_ROWS: u16 = 2;

/// Draw the unified `/model` picker overlay.
pub(super) fn draw_model_hub(frame: &mut Frame<'_>, area: Rect, app: &App) {
    use crate::model_hub::{ListRow, Pick, ProviderFilter};
    let Some(hub) = &app.model_hub else {
        return;
    };
    let assigning = match &hub.pick {
        Pick::Assign(role) => Some(crate::roles::role(role).map_or(role.as_str(), |role| role.label)),
        Pick::Use => None,
    };
    let hints: &[(&str, &str)] = match assigning {
        Some(_) => &[
            ("enter", "assign"),
            ("tab", "provider"),
            ("^X", "inherit"),
            ("^R", "refresh"),
            ("esc", "back"),
        ],
        None => &[
            ("enter", "switch"),
            ("tab", "provider"),
            ("^P", "pin"),
            ("^E", "effort"),
            ("^A", "add provider"),
            ("^R", "refresh"),
            ("esc", "close"),
        ],
    };
    let title = match assigning {
        Some(role) => format!("MODEL · choose {}", role.to_ascii_lowercase()),
        None => {
            let effort = app
                .config
                .reasoning_effort
                .map(|e| format!(" · effort: {}", e.label()))
                .unwrap_or_default();
            format!("MODELS{effort}")
        }
    };
    let inner = open_overlay(frame, area, &title, primary(), &[]);
    if inner.height < 6 || inner.width < 20 {
        return;
    }

    // Layout inside overlay:
    //   row 0: provider filter pills
    //   row 1: search input
    //   row 2: rule
    //   rows 3..body_end: scrollable model list
    //   body_end..footer_y: rule + detail line
    //   footer_y..bottom: rule + hints
    let footer = Rect { y: inner.bottom().saturating_sub(2), height: 2, ..inner };
    frame.render_widget(Paragraph::new(Text::from(vec![ui::rule(inner.width), Line::from(ui::hints(hints))])), footer);

    let pill_area = Rect { y: inner.y, height: 1, ..inner };
    draw_provider_pills(frame, pill_area, app, hub);

    let search_area = Rect { y: inner.y + 1, height: 1, ..inner };
    let placeholder = match hub.current_filter() {
        ProviderFilter::All => "type to search across all providers…".to_owned(),
        ProviderFilter::Provider { name, .. } => format!("type to search {name}…"),
    };
    let query_span = if hub.search.is_empty() { fg(placeholder, rail()) } else { fg(hub.search.clone(), text()) };
    frame.render_widget(
        Paragraph::new(Line::from(vec![bold(format!(" {} ", ui::glyphs().prompt), primary()), query_span])),
        search_area,
    );

    let rule_area = Rect { y: inner.y + 2, height: 1, ..inner };
    frame.render_widget(Paragraph::new(ui::rule(inner.width)), rule_area);

    let body_y = inner.y + 3;
    let body_height = footer.y.saturating_sub(body_y);
    if body_height <= HUB_DETAIL_ROWS {
        return;
    }
    let body = Rect { y: body_y, height: body_height, ..inner };

    let active_ref = app.hub_active_ref(hub);
    let list = crate::model_hub::build_list(&app.settings, &app.catalogs, hub.current_filter(), &hub.search, &active_ref);
    let list_height = body.height.saturating_sub(HUB_DETAIL_ROWS) as usize;
    app.hub_rows.set(list_height.max(1));

    let width = body.width as usize;
    let visible_rows: Vec<ListRow> = list.rows.iter().skip(hub.window).take(list_height).copied().collect();

    // Measure metric columns over the visible model rows only.
    let visible_cells: Vec<Option<Vec<String>>> = visible_rows
        .iter()
        .map(|row| match row {
            ListRow::Section(_) => None,
            ListRow::Model(idx) => {
                let entry = &list.entries[*idx];
                let ctx = entry.card.as_ref().map(|c| c.context_label()).unwrap_or_default();
                let cost = entry.card.as_ref().map(|c| c.cost_label()).unwrap_or_default();
                Some(vec![ctx, cost])
            }
        })
        .collect();
    let widths = ui::metric_widths(visible_cells.iter().flatten().map(Vec::as_slice), 2);
    let metrics = ui::metrics_width(&widths);

    let mut lines: Vec<Line<'static>> = Vec::new();
    if list.entries.is_empty() {
        lines.push(Line::default());
        lines.push(Line::from(fg(app.hub_empty_message(hub), muted())));
    } else {
        for (offset, row) in visible_rows.iter().enumerate() {
            let rect = Rect { y: body.y + lines.len() as u16, height: 1, ..body };
            match row {
                ListRow::Section(label) => {
                    lines.push(Line::from(vec![
                        Span::raw("  "),
                        bold(label.to_ascii_uppercase(), rail()),
                    ]));
                }
                ListRow::Model(idx) => {
                    let entry = &list.entries[*idx];
                    app.hits.borrow_mut().hub_body.push((rect, *idx));
                    let selected = *idx == hub.selected;
                    let state = app.row_state(rect, selected);

                    let mut content: Vec<Span<'static>> = Vec::new();
                    if entry.favorite {
                        content.push(fg("★ ", primary()));
                    } else {
                        content.push(Span::raw("  "));
                    }
                    if entry.active {
                        content.push(ui::state_mark(true));
                        content.push(Span::raw(" "));
                    } else {
                        content.push(Span::raw("  "));
                    }
                    if matches!(hub.current_filter(), ProviderFilter::All) {
                        content.push(fg(format!("{}/", entry.provider), rail()));
                    }
                    content.push(Span::styled(
                        entry.model.clone(),
                        Style::default().fg(if selected { primary() } else { text() }).add_modifier(if selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                    ));
                    if !entry.overrides.is_empty() {
                        content.push(fg(format!("  {}", entry.overrides), muted()));
                    }
                    let label_width = width.saturating_sub(metrics + 4);
                    let mut rendered = ui::fit(content, label_width);
                    if let Some(cells) = &visible_cells[offset]
                        && metrics > 0
                    {
                        rendered.push(Span::raw("  "));
                        rendered.extend(ui::metric_cells(cells, &widths));
                    }
                    lines.push(ui::list_row(state, width, rendered));
                }
            }
        }
    }

    while lines.len() + HUB_DETAIL_ROWS as usize <= body.height as usize {
        lines.push(Line::default());
    }
    lines.truncate(body.height.saturating_sub(HUB_DETAIL_ROWS) as usize);
    lines.push(ui::rule(body.width));
    let selected_entry = list.entries.get(hub.selected);
    lines.push(hub_detail(selected_entry, width.saturating_sub(2)));
    frame.render_widget(Paragraph::new(Text::from(lines)), body);
}

/// Draw the clickable provider filter pills along the top row.
fn draw_provider_pills(frame: &mut Frame<'_>, area: Rect, app: &App, hub: &crate::model_hub::ModelHub) {
    use crate::model_hub::{Catalog, ProviderFilter};
    let mut spans: Vec<Span<'static>> = vec![Span::raw(" ")];
    let mut cursor_x = area.x + 1;
    let max_x = area.right();

    for (index, filter) in hub.filters.iter().enumerate() {
        let label = match filter {
            ProviderFilter::All => "All".to_owned(),
            ProviderFilter::Provider { id, name } => {
                let catalog = app.catalogs.get(id).unwrap_or(&Catalog::Idle);
                format!("{name} ({})", catalog.annotation())
            }
        };
        let active = index == hub.filter_index;
        let text_str = if active { format!("[{label}]") } else { format!(" {label} ") };
        let w = text_str.chars().count() as u16;
        if cursor_x + w >= max_x {
            break;
        }
        let rect = Rect { x: cursor_x, y: area.y, width: w, height: 1 };
        app.hits.borrow_mut().hub_scope.push((rect, index));
        spans.push(if active { bold(text_str, primary()) } else { fg(text_str, muted()) });
        spans.push(Span::raw(" "));
        cursor_x += w + 1;
    }

    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// One-line fact summary for the currently highlighted model.
pub(super) fn hub_detail(entry: Option<&crate::model_hub::ModelEntry>, width: usize) -> Line<'static> {
    let Some(entry) = entry else {
        return Line::default();
    };
    let mut facts = Vec::new();
    if let Some(card) = &entry.card {
        facts.push(card.name.clone().unwrap_or_else(|| entry.reference.clone()));
        let context = card.context_label();
        if !context.is_empty() {
            facts.push(context);
        }
        if let Some(output) = card.max_output_tokens {
            facts.push(format!("{} out", ui::format_count(output as u64)));
        }
        let cost = card.cost_label();
        if !cost.is_empty() {
            facts.push(if cost == "free" { cost } else { format!("{cost} per M") });
        }
        if card.reasoning {
            facts.push("reasoning".to_owned());
        }
        if card.vision {
            facts.push("vision".to_owned());
        }
        if let Some(description) = &card.description {
            facts.push(description.clone());
        }
    } else {
        facts.push(entry.reference.clone());
        facts.push(entry.provider_name.clone());
    }
    let mut spans = vec![Span::raw("  ")];
    spans.extend(ui::fit(ui::facts(&facts).spans, width));
    Line::from(spans)
}

/// Keyboard handler for the unified `/model` picker.
pub(super) fn handle_model_hub_key(app: &mut App, key: KeyEvent) {
    use crate::model_hub::Pick;
    let Some(hub) = app.model_hub.clone() else {
        return;
    };
    let visible = app.hub_rows.get().max(1);
    let active_ref = app.hub_active_ref(&hub);
    let list = crate::model_hub::build_list(&app.settings, &app.catalogs, hub.current_filter(), &hub.search, &active_ref);

    match key.code {
        KeyCode::Esc => {
            if !hub.search.is_empty() {
                if let Some(hub) = app.model_hub.as_mut() {
                    hub.search.clear();
                    hub.reset_body();
                }
            } else {
                app.model_hub = None;
            }
        }
        KeyCode::Tab => {
            if let Some(hub) = app.model_hub.as_mut() {
                hub.cycle_filter(1);
            }
        }
        KeyCode::BackTab => {
            if let Some(hub) = app.model_hub.as_mut() {
                hub.cycle_filter(-1);
            }
        }
        KeyCode::Left if hub.search.is_empty() => {
            if let Some(hub) = app.model_hub.as_mut() {
                hub.cycle_filter(-1);
            }
        }
        KeyCode::Right if hub.search.is_empty() => {
            if let Some(hub) = app.model_hub.as_mut() {
                hub.cycle_filter(1);
            }
        }
        KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
            let page = visible as isize;
            let delta = match key.code {
                KeyCode::Up => -1,
                KeyCode::Down => 1,
                KeyCode::PageUp => -page,
                _ => page,
            };
            if let Some(hub) = app.model_hub.as_mut() {
                hub.move_selection(delta, &list, visible);
            }
        }
        KeyCode::Enter => app.accept_model_hub(),
        KeyCode::Char('p') if ctrl(key, 'p') => {
            if let Some(entry) = list.entries.get(hub.selected) {
                let reference = entry.reference.clone();
                let pinned = app.settings.toggle_favorite(&reference);
                let _ = app.settings.save(&app.config.paths);
                app.status = if pinned {
                    format!("pinned {reference}")
                } else {
                    format!("unpinned {reference}")
                };
            }
        }
        KeyCode::Char('e') if ctrl(key, 'e') => {
            app.cycle_effort();
        }
        KeyCode::Char('a') if ctrl(key, 'a') => {
            app.model_hub = None;
            app.open_provider_picker();
        }
        KeyCode::Char('r') if ctrl(key, 'r') => {
            if let Some(id) = hub.scoped_provider().map(str::to_owned) {
                app.refresh_catalog(&id, true);
                app.status = format!("refreshing {id} models…");
            } else {
                app.refresh_all_catalogs(true);
                app.status = "refreshing all provider catalogs…".to_owned();
            }
        }
        KeyCode::Char('x') if ctrl(key, 'x') && matches!(hub.pick, Pick::Assign(_)) => {
            if let Pick::Assign(role) = hub.pick {
                app.model_hub = None;
                app.assign_role(&role, None);
            }
        }
        KeyCode::Backspace => {
            if let Some(hub) = app.model_hub.as_mut() {
                hub.search.pop();
                hub.reset_body();
            }
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT) => {
            if let Some(hub) = app.model_hub.as_mut() {
                hub.search.push(ch);
                hub.reset_body();
            }
        }
        _ => {}
    }
}

impl App {
    /// The session's mode, as the shared flag has it now.
    pub(super) fn mode(&self) -> Permission {
        if self.yolo.load(Ordering::Relaxed) { Permission::Yolo } else { Permission::Auto }
    }

    /// Which model reference is marked active in the picker.
    pub(super) fn hub_active_ref(&self, hub: &crate::model_hub::ModelHub) -> String {
        match &hub.pick {
            crate::model_hub::Pick::Assign(role) => {
                self.settings.resolve_role(role).map(|r| r.model).unwrap_or_default()
            }
            crate::model_hub::Pick::Use => self.config.model_ref(),
        }
    }

    fn hub_empty_message(&self, hub: &crate::model_hub::ModelHub) -> String {
        use crate::model_hub::{Catalog, ProviderFilter};
        if self.settings.providers.is_empty() {
            return "  No providers connected yet — press ^A to add one.".to_owned();
        }
        if !hub.search.is_empty() {
            return "  Nothing matches that search.".to_owned();
        }
        match hub.current_filter() {
            ProviderFilter::Provider { id, .. } => match self.catalogs.get(id).unwrap_or(&Catalog::Idle) {
                Catalog::Loading => "  Asking the provider what it serves…".to_owned(),
                Catalog::Failed(error) => format!("  {error}"),
                Catalog::Idle => "  Loading models…".to_owned(),
                Catalog::Ready(_) => {
                    "  This provider lists no models. Add some under /config → Providers → Advanced → Extra models."
                        .to_owned()
                }
            },
            ProviderFilter::All => {
                let any_loading = self.catalogs.values().any(|c| matches!(c, Catalog::Loading));
                if any_loading {
                    "  Loading models from your providers…".to_owned()
                } else {
                    "  No models listed yet. Press ^R to refresh or ^A to connect a provider.".to_owned()
                }
            }
        }
    }

    /// Open the unified `/model` picker across all providers.
    pub(super) fn open_model_hub(&mut self) {
        self.open_model_hub_query("");
    }

    /// Open the unified `/model` picker pre-filtered to `query`.
    pub(super) fn open_model_hub_query(&mut self, query: &str) {
        self.refresh_all_catalogs(false);
        let hub = crate::model_hub::ModelHub::with_query(&self.settings, query);
        self.model_hub = Some(hub);
    }

    /// Open the unified picker to assign a model to `role`.
    pub(super) fn open_role_picker(&mut self, role: &str) {
        self.refresh_all_catalogs(false);
        self.model_hub = Some(crate::model_hub::ModelHub::assigning(&self.settings, role));
    }

    /// Open the unified picker scoped to a single provider.
    pub(super) fn open_provider_models(&mut self, provider: &str) {
        self.refresh_catalog(provider, false);
        self.model_hub = Some(crate::model_hub::ModelHub::for_provider(&self.settings, provider));
    }

    /// Refresh catalogs for every configured provider in the background.
    pub(super) fn refresh_all_catalogs(&mut self, force: bool) {
        let ids: Vec<String> = self.settings.providers.keys().cloned().collect();
        for id in ids {
            self.refresh_catalog(&id, force);
        }
    }

    /// Ask `provider` for its models in the background.
    pub(super) fn refresh_catalog(&mut self, provider: &str, force: bool) {
        use crate::model_hub::Catalog;
        let Some(config) = self.settings.providers.get(provider) else {
            return;
        };
        let showing = matches!(self.catalogs.get(provider), Some(Catalog::Ready(_)));
        if matches!(self.catalogs.get(provider), Some(Catalog::Loading)) {
            return;
        }
        let stale =
            crate::providers::cached_catalog(&self.config.paths, provider).is_none_or(|catalog| catalog.is_stale());
        if !force && showing && !stale {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let connection = if self.config.connection.provider == provider {
            self.config.connection.clone()
        } else {
            crate::providers::Connection::resolve(provider, config, &self.credentials)
        };
        if !showing {
            self.catalogs.insert(provider.to_owned(), Catalog::Loading);
        }
        let paths = self.config.paths.clone();
        let sender = self.background_tx.clone();
        let provider = provider.to_owned();
        runtime.spawn(async move {
            let result = crate::providers::catalog(&paths, &connection, force)
                .await
                .map(|catalog| catalog.models)
                .map_err(|error| format!("{error:#}"));
            let _ = sender.send(Background::Catalog { provider, result });
        });
    }

    /// Switch the session and default model to `reference` (`provider/model`).
    pub(super) fn use_model(&mut self, reference: &str) {
        let previous = self.settings.model.clone();
        let previous_recent = self.settings.recent_models.clone();
        self.settings.select_model(reference);
        match self.save_and_apply_settings() {
            Ok(()) => self.status = format!("model: {}", self.config.model_ref()),
            Err(error) => {
                self.settings.model = previous;
                self.settings.recent_models = previous_recent;
                self.status = format!("could not switch model: {error:#}");
            }
        }
    }

    /// Assign `reference` to a background `role` (`aux`, `review`, `subagent`, `compaction`),
    /// or `None` to inherit the fallback chain.
    pub(super) fn assign_role(&mut self, role: &str, reference: Option<String>) {
        let label = crate::roles::role(role).map_or(role, |role| role.label);
        self.settings.set_role_model(role, reference.clone());
        match self.save_and_apply_settings() {
            Ok(()) => {
                self.status = match reference {
                    Some(model) => format!("{label}: {model}"),
                    None => format!("{label}: inherits default"),
                };
            }
            Err(error) => self.status = format!("could not save: {error:#}"),
        }
    }

    /// Accept the highlighted model in the `/model` picker.
    pub(super) fn accept_model_hub(&mut self) {
        use crate::model_hub::Pick;
        let Some(hub) = self.model_hub.clone() else {
            return;
        };
        let active_ref = self.hub_active_ref(&hub);
        let list =
            crate::model_hub::build_list(&self.settings, &self.catalogs, hub.current_filter(), &hub.search, &active_ref);
        let Some(entry) = list.entries.get(hub.selected) else {
            return;
        };
        let reference = entry.reference.clone();
        self.model_hub = None;
        match hub.pick {
            Pick::Use => self.use_model(&reference),
            Pick::Assign(role) => self.assign_role(&role, Some(reference)),
        }
    }
}
